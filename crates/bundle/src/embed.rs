use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::mem::offset_of;
use std::ops::Range;
use std::path::Path;

use anyhow::{Context, ensure};
use object::macho::{
    self, LinkeditDataCommand, LoadCommandType, MachHeader64, Section64, SegmentCommand64,
    SymtabCommand,
};
use object::read::elf::ElfFile64;
use object::read::macho::MachOFile64;
use object::{Endianness, LittleEndian};
use sha2::{Digest, Sha256};

use crate::archive::{MAGIC, MAX_MANIFEST_BYTES, MAX_PAYLOAD_BYTES};
use crate::temp;

const TRAILER_MAGIC: &[u8; 16] = b"RAPIRA_TRAILER\0\0";
const TRAILER_LEN: usize = 8 + TRAILER_MAGIC.len();
const MAX_EMBEDDED_BYTES: u64 = MAX_PAYLOAD_BYTES + MAX_MANIFEST_BYTES as u64 + 1024;

// Apple Mach-O code signature blob constants (osfmk/kern/cs_blobs.h).
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;
const CSSLOT_CODEDIRECTORY: u32 = 0;
const CS_CD_VERSION: u32 = 0x0002_0400;
const CS_ADHOC: u32 = 0x0000_0002;
const CS_LINKER_SIGNED: u32 = 0x0002_0000;
const CS_HASH_TYPE_SHA256: u8 = 2;
const CS_PAGE_SIZE: usize = 4096;
const CS_PAGE_SIZE_SHIFT: u8 = 12;
const CS_EXECSEG_MAIN_BINARY: u64 = 0x1;
const CS_SUPERBLOB_SIZE: usize = 12;
const CS_BLOB_INDEX_SIZE: usize = 8;
const CS_CODE_DIRECTORY_SIZE: usize = 88;
const CS_IDENT: &[u8] = b"rapira\0";

const MACHO_HEADER_SIZE: usize = size_of::<MachHeader64<LittleEndian>>();
const MACHO_SEGMENT_SIZE: usize = size_of::<SegmentCommand64<LittleEndian>>();
const MACHO_SECTION_SIZE: usize = size_of::<Section64<LittleEndian>>();
const MACHO_SYMTAB_SIZE: usize = size_of::<SymtabCommand<LittleEndian>>();
const MACHO_LINKEDIT_DATA_SIZE: usize = size_of::<LinkeditDataCommand<LittleEndian>>();
const MACHO_PAGE_SIZE: u64 = 0x4000;
const MAX_MACHO_CMDS_SIZE: usize = 1024 * 1024;

#[derive(Clone, Copy)]
enum BinaryFormat {
    Elf64,
    MachO64,
}

struct TextSegment {
    fileoff: u64,
    filesize: u64,
}

struct LinkeditSegment {
    cmd_off: usize,
    fileoff: u64,
}

struct CodeSigCmd {
    cmd_off: usize,
    dataoff: usize,
    datasize: usize,
}

struct SymtabCmdInfo {
    cmd_off: usize,
    stroff: usize,
    strsize: usize,
}

struct MachoLayout {
    text_seg: Option<TextSegment>,
    linkedit: Option<LinkeditSegment>,
    code_sig: Option<CodeSigCmd>,
    symtab: Option<SymtabCmdInfo>,
    min_data_off: usize,
}

/// Validated base executable without an existing embedded bundle.
pub struct BaseBinary {
    bytes: Vec<u8>,
    format: BinaryFormat,
}

impl BaseBinary {
    /// Parses `bytes` as a 64-bit ELF or 64-bit Mach-O executable and rejects already-packed binaries.
    pub fn parse(bytes: Vec<u8>) -> anyhow::Result<Self> {
        let format = detect_format(&bytes).ok_or_else(|| {
            anyhow::anyhow!("unsupported base binary format (expected 64-bit ELF or 64-bit Mach-O)")
        })?;
        ensure!(
            extract_range_with_format(&bytes, format).is_none(),
            "base binary already contains an embedded bundle; pass a clean rapira executable"
        );
        Ok(Self { bytes, format })
    }

    /// Embeds `bundle_bytes` into a copy of this binary and writes the packed executable atomically to `output`.
    #[optimize(size)]
    pub fn embed_into(&self, bundle_bytes: &[u8], output: &Path) -> anyhow::Result<()> {
        let out_bytes = embed_bytes_with_format(&self.bytes, self.format, bundle_bytes)?;
        write_executable(&out_bytes, output)
    }
}

#[optimize(size)]
fn write_executable(out_bytes: &[u8], output: &Path) -> anyhow::Result<()> {
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("creating output directory {}", parent.display()))?;

    let (mut file, mut guard) =
        temp::create_unique(parent, ".rapira-pack-", ".tmp", false, |tmp_path| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(tmp_path)
        })
        .map_err(|(tmp_path, e)| {
            anyhow::Error::new(e)
                .context(format!("creating temporary output {}", tmp_path.display()))
        })?;

    file.write_all(out_bytes)
        .with_context(|| format!("writing packed binary {}", guard.path().display()))?;
    file.sync_all()
        .with_context(|| format!("syncing packed binary {}", guard.path().display()))?;
    drop(file);

    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(guard.path(), fs::Permissions::from_mode(0o755))
        .with_context(|| format!("setting executable bit on {}", guard.path().display()))?;

    fs::rename(guard.path(), output)
        .with_context(|| format!("moving packed binary to {}", output.display()))?;
    guard.disarm();
    Ok(())
}

/// Returns `true` when the currently running executable already carries an embedded bundle.
pub fn has_embedded_bundle() -> anyhow::Result<bool> {
    let mut file = open_current_exe()?;
    Ok(locate_in_file(&mut file)?.is_some())
}

/// Reads the raw embedded bundle bytes from the currently running executable, if present.
pub fn find_embedded() -> anyhow::Result<Option<Vec<u8>>> {
    let mut file = open_current_exe()?;
    let Some(range) = locate_in_file(&mut file)? else {
        return Ok(None);
    };
    let len =
        usize::try_from(range.end - range.start).context("embedded bundle length overflow")?;
    let mut buf = vec![0u8; len];
    file.seek(SeekFrom::Start(range.start))
        .context("seeking to embedded bundle")?;
    file.read_exact(&mut buf)
        .context("reading embedded bundle from executable")?;
    Ok(Some(buf))
}

fn detect_format(bytes: &[u8]) -> Option<BinaryFormat> {
    if bytes.get(..5) == Some(&[0x7f, b'E', b'L', b'F', 2])
        && ElfFile64::<Endianness>::parse(bytes).is_ok()
    {
        return Some(BinaryFormat::Elf64);
    }
    if bytes.get(..4) == Some(&macho::MH_MAGIC_64.to_le_bytes())
        && MachOFile64::<Endianness>::parse(bytes).is_ok()
    {
        return Some(BinaryFormat::MachO64);
    }
    None
}

fn embed_bytes_with_format(
    base_binary: &[u8],
    format: BinaryFormat,
    bundle_bytes: &[u8],
) -> anyhow::Result<Vec<u8>> {
    ensure!(
        bundle_bytes.starts_with(MAGIC),
        "bundle payload does not start with valid bundle magic"
    );
    ensure!(
        (bundle_bytes.len() as u64) <= MAX_EMBEDDED_BYTES,
        "bundle payload exceeds maximum embedded size"
    );
    match format {
        BinaryFormat::Elf64 => Ok(embed_elf(base_binary, bundle_bytes)),
        BinaryFormat::MachO64 => embed_macho(base_binary, bundle_bytes),
    }
}

fn embed_elf(base_binary: &[u8], bundle_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(base_binary.len() + bundle_bytes.len() + TRAILER_LEN);
    out.extend_from_slice(base_binary);
    out.extend_from_slice(bundle_bytes);
    out.extend_from_slice(&(bundle_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(TRAILER_MAGIC);
    out
}

fn scan_macho_cmds(cmds: &[u8], ncmds: u32, file_len: usize) -> anyhow::Result<MachoLayout> {
    let mut text_seg: Option<TextSegment> = None;
    let mut linkedit: Option<LinkeditSegment> = None;
    let mut code_sig: Option<CodeSigCmd> = None;
    let mut symtab: Option<SymtabCmdInfo> = None;
    let mut min_data_off = file_len;

    let mut off = 0usize;
    for _ in 0..ncmds {
        ensure!(off + 8 <= cmds.len(), "Mach-O load command is truncated");
        let cmd = LoadCommandType(read_u32_le(cmds, off)?);
        let cmdsize = read_u32_le(cmds, off + 4)? as usize;
        ensure!(
            cmdsize >= 8 && off + cmdsize <= cmds.len(),
            "Mach-O load command size is invalid"
        );
        let cmd_off = MACHO_HEADER_SIZE + off;
        match cmd {
            macho::LC_SEGMENT_64 => {
                ensure!(
                    cmdsize >= MACHO_SEGMENT_SIZE,
                    "Mach-O LC_SEGMENT_64 is truncated"
                );
                let segname = &cmds[off + 8..off + 24];
                let fileoff = read_u64_le(
                    cmds,
                    off + offset_of!(SegmentCommand64<LittleEndian>, fileoff),
                )?;
                let filesize = read_u64_le(
                    cmds,
                    off + offset_of!(SegmentCommand64<LittleEndian>, filesize),
                )?;
                let nsects = read_u32_le(
                    cmds,
                    off + offset_of!(SegmentCommand64<LittleEndian>, nsects),
                )? as usize;
                if fileoff > 0 {
                    min_data_off = min_data_off.min(usize::try_from(fileoff).unwrap_or(usize::MAX));
                }
                let sects_size = nsects
                    .checked_mul(MACHO_SECTION_SIZE)
                    .ok_or_else(|| anyhow::anyhow!("Mach-O section count overflow"))?;
                ensure!(
                    MACHO_SEGMENT_SIZE + sects_size <= cmdsize,
                    "Mach-O segment sections exceed command size"
                );
                for s in 0..nsects {
                    let sec_off = off + MACHO_SEGMENT_SIZE + s * MACHO_SECTION_SIZE;
                    let data_off =
                        read_u32_le(cmds, sec_off + offset_of!(Section64<LittleEndian>, offset))?
                            as usize;
                    if data_off > 0 {
                        min_data_off = min_data_off.min(data_off);
                    }
                }
                if segname_eq(segname, b"__TEXT") {
                    text_seg = Some(TextSegment { fileoff, filesize });
                } else if segname_eq(segname, b"__LINKEDIT") {
                    linkedit = Some(LinkeditSegment { cmd_off, fileoff });
                }
            }
            macho::LC_CODE_SIGNATURE => {
                ensure!(
                    cmdsize >= MACHO_LINKEDIT_DATA_SIZE,
                    "Mach-O LC_CODE_SIGNATURE is truncated"
                );
                let dataoff = read_u32_le(
                    cmds,
                    off + offset_of!(LinkeditDataCommand<LittleEndian>, dataoff),
                )? as usize;
                let datasize = read_u32_le(
                    cmds,
                    off + offset_of!(LinkeditDataCommand<LittleEndian>, datasize),
                )? as usize;
                code_sig = Some(CodeSigCmd {
                    cmd_off,
                    dataoff,
                    datasize,
                });
            }
            macho::LC_SYMTAB => {
                ensure!(
                    cmdsize >= MACHO_SYMTAB_SIZE,
                    "Mach-O LC_SYMTAB is truncated"
                );
                let stroff =
                    read_u32_le(cmds, off + offset_of!(SymtabCommand<LittleEndian>, stroff))?
                        as usize;
                let strsize =
                    read_u32_le(cmds, off + offset_of!(SymtabCommand<LittleEndian>, strsize))?
                        as usize;
                symtab = Some(SymtabCmdInfo {
                    cmd_off,
                    stroff,
                    strsize,
                });
            }
            _ => {}
        }
        off += cmdsize;
    }

    Ok(MachoLayout {
        text_seg,
        linkedit,
        code_sig,
        symtab,
        min_data_off,
    })
}

/// Appends `[pad][bundle][trailer]` to the tail of `__LINKEDIT` before `LC_CODE_SIGNATURE` and
/// writes an ad-hoc SHA-256 `CodeDirectory` so macOS executes the binary.
/// Keeping `__LINKEDIT.fileoff` unchanged avoids shifting any existing Mach-O load-command offsets.
fn embed_macho(base_binary: &[u8], bundle_bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    ensure!(
        base_binary.len() >= MACHO_HEADER_SIZE,
        "Mach-O binary header is truncated"
    );
    let ncmds = read_u32_le(base_binary, offset_of!(MachHeader64<LittleEndian>, ncmds))?;
    let sizeofcmds = read_u32_le(
        base_binary,
        offset_of!(MachHeader64<LittleEndian>, sizeofcmds),
    )? as usize;
    let cmds_end = MACHO_HEADER_SIZE
        .checked_add(sizeofcmds)
        .filter(|&end| end <= base_binary.len())
        .ok_or_else(|| anyhow::anyhow!("Mach-O load commands exceed file size"))?;

    let MachoLayout {
        text_seg,
        linkedit,
        code_sig,
        symtab,
        min_data_off,
    } = scan_macho_cmds(
        &base_binary[MACHO_HEADER_SIZE..cmds_end],
        ncmds,
        base_binary.len(),
    )?;

    let text_seg =
        text_seg.ok_or_else(|| anyhow::anyhow!("Mach-O binary is missing __TEXT segment"))?;
    let linkedit =
        linkedit.ok_or_else(|| anyhow::anyhow!("Mach-O binary is missing __LINKEDIT segment"))?;
    let linkedit_fileoff_usize =
        usize::try_from(linkedit.fileoff).context("Mach-O __LINKEDIT offset overflow")?;

    let (pre_sig_end, cs_cmd_off, add_cs_cmd) = match code_sig {
        Some(sig) => {
            ensure!(
                sig.dataoff >= linkedit_fileoff_usize
                    && sig.dataoff.saturating_add(sig.datasize) <= base_binary.len(),
                "Mach-O LC_CODE_SIGNATURE points outside __LINKEDIT"
            );
            (sig.dataoff, sig.cmd_off, false)
        }
        None => {
            let new_cmds_end = cmds_end + MACHO_LINKEDIT_DATA_SIZE;
            ensure!(
                min_data_off >= new_cmds_end
                    && base_binary[cmds_end..new_cmds_end].iter().all(|&b| b == 0),
                "Mach-O header has no padding to add LC_CODE_SIGNATURE"
            );
            (base_binary.len(), cmds_end, true)
        }
    };
    ensure!(
        linkedit_fileoff_usize <= pre_sig_end,
        "Mach-O __LINKEDIT offset exceeds binary size"
    );

    // Place 16-byte alignment padding before the bundle so the trailer ends directly at new_sig_off.
    let payload_and_trailer = bundle_bytes.len() + TRAILER_LEN;
    let pad = (16 - ((pre_sig_end + payload_and_trailer) % 16)) % 16;
    let new_sig_off = pre_sig_end + pad + payload_and_trailer;
    let new_sig_off_u32 = u32::try_from(new_sig_off)
        .context("packed Mach-O exceeds 4 GiB code signature offset limit")?;

    let n_hashes = new_sig_off.div_ceil(CS_PAGE_SIZE);
    let cdir_len = CS_CODE_DIRECTORY_SIZE + CS_IDENT.len() + n_hashes * 32;
    let sig_size = CS_SUPERBLOB_SIZE + CS_BLOB_INDEX_SIZE + cdir_len;
    let sig_size_u32 = u32::try_from(sig_size).context("Mach-O code signature size overflow")?;

    let mut out = Vec::with_capacity(new_sig_off + sig_size);
    out.extend_from_slice(&base_binary[..pre_sig_end]);
    out.resize(pre_sig_end + pad, 0);
    out.extend_from_slice(bundle_bytes);
    out.extend_from_slice(&(bundle_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(TRAILER_MAGIC);
    debug_assert_eq!(out.len(), new_sig_off);

    // Patch Mach-O headers before computing page hashes over out[0..new_sig_off].
    if add_cs_cmd {
        write_u32_le(
            &mut out,
            offset_of!(MachHeader64<LittleEndian>, ncmds),
            ncmds + 1,
        );
        write_u32_le(
            &mut out,
            offset_of!(MachHeader64<LittleEndian>, sizeofcmds),
            (sizeofcmds + MACHO_LINKEDIT_DATA_SIZE) as u32,
        );
        write_u32_le(&mut out, cs_cmd_off, macho::LC_CODE_SIGNATURE.0);
        write_u32_le(&mut out, cs_cmd_off + 4, MACHO_LINKEDIT_DATA_SIZE as u32);
    }
    write_u32_le(
        &mut out,
        cs_cmd_off + offset_of!(LinkeditDataCommand<LittleEndian>, dataoff),
        new_sig_off_u32,
    );
    write_u32_le(
        &mut out,
        cs_cmd_off + offset_of!(LinkeditDataCommand<LittleEndian>, datasize),
        sig_size_u32,
    );

    let new_linkedit_filesize = (new_sig_off + sig_size - linkedit_fileoff_usize) as u64;
    let new_linkedit_vmsize = new_linkedit_filesize.next_multiple_of(MACHO_PAGE_SIZE);
    write_u64_le(
        &mut out,
        linkedit.cmd_off + offset_of!(SegmentCommand64<LittleEndian>, vmsize),
        new_linkedit_vmsize,
    );
    write_u64_le(
        &mut out,
        linkedit.cmd_off + offset_of!(SegmentCommand64<LittleEndian>, filesize),
        new_linkedit_filesize,
    );

    // When the string table ends right at the old signature (within 16-byte alignment padding),
    // extend strsize to new_sig_off so re-signing with `codesign --force` preserves the bundle.
    if let Some(sym) = symtab
        && sym.stroff >= linkedit_fileoff_usize
        && let Some(str_end) = sym.stroff.checked_add(sym.strsize)
        && pre_sig_end.checked_sub(str_end).is_some_and(|gap| gap < 16)
    {
        let new_strsize =
            u32::try_from(new_sig_off - sym.stroff).context("Mach-O string table size overflow")?;
        write_u32_le(
            &mut out,
            sym.cmd_off + offset_of!(SymtabCommand<LittleEndian>, strsize),
            new_strsize,
        );
    }

    // Append SuperBlob + BlobIndex + CodeDirectory + per-4KiB-page SHA-256 hashes.
    out.extend_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
    out.extend_from_slice(&sig_size_u32.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());

    out.extend_from_slice(&CSSLOT_CODEDIRECTORY.to_be_bytes());
    out.extend_from_slice(&((CS_SUPERBLOB_SIZE + CS_BLOB_INDEX_SIZE) as u32).to_be_bytes());

    out.extend_from_slice(&CSMAGIC_CODEDIRECTORY.to_be_bytes());
    out.extend_from_slice(&(cdir_len as u32).to_be_bytes());
    out.extend_from_slice(&CS_CD_VERSION.to_be_bytes());
    out.extend_from_slice(&(CS_ADHOC | CS_LINKER_SIGNED).to_be_bytes());
    out.extend_from_slice(&((CS_CODE_DIRECTORY_SIZE + CS_IDENT.len()) as u32).to_be_bytes());
    out.extend_from_slice(&(CS_CODE_DIRECTORY_SIZE as u32).to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes()); // n_special_slots
    out.extend_from_slice(&(n_hashes as u32).to_be_bytes());
    out.extend_from_slice(&new_sig_off_u32.to_be_bytes()); // code_limit
    out.push(32); // hash_size (SHA-256)
    out.push(CS_HASH_TYPE_SHA256);
    out.push(0); // platform
    out.push(CS_PAGE_SIZE_SHIFT);
    out.extend_from_slice(&0u32.to_be_bytes()); // spare2
    out.extend_from_slice(&0u32.to_be_bytes()); // scatter_offset
    out.extend_from_slice(&0u32.to_be_bytes()); // team_offset
    out.extend_from_slice(&0u32.to_be_bytes()); // spare3
    out.extend_from_slice(&0u64.to_be_bytes()); // code_limit64
    out.extend_from_slice(&text_seg.fileoff.to_be_bytes());
    out.extend_from_slice(&text_seg.filesize.to_be_bytes());
    out.extend_from_slice(&CS_EXECSEG_MAIN_BINARY.to_be_bytes());
    out.extend_from_slice(CS_IDENT);

    let mut hasher = Sha256::new();
    let mut pos = 0usize;
    while pos < new_sig_off {
        let end = (pos + CS_PAGE_SIZE).min(new_sig_off);
        hasher.update(&out[pos..end]);
        let digest = hasher.finalize_reset();
        out.extend_from_slice(&digest);
        pos = end;
    }
    debug_assert_eq!(out.len(), new_sig_off + sig_size);
    Ok(out)
}

fn extract_range_with_format(bytes: &[u8], format: BinaryFormat) -> Option<Range<usize>> {
    let mut cursor = Cursor::new(bytes);
    let file_len = bytes.len() as u64;
    let end = match format {
        BinaryFormat::Elf64 => file_len,
        BinaryFormat::MachO64 => macho_trailer_end_from_reader(&mut cursor, file_len).ok()?,
    };
    let range = locate_in_reader(&mut cursor, end, file_len).ok()??;
    Some(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
}

fn macho_trailer_end_from_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> anyhow::Result<u64> {
    if file_len < MACHO_HEADER_SIZE as u64 {
        return Ok(0);
    }
    reader
        .seek(SeekFrom::Start(0))
        .context("seeking to Mach-O header")?;
    let mut hdr = [0u8; MACHO_HEADER_SIZE];
    reader
        .read_exact(&mut hdr)
        .context("reading Mach-O header")?;
    if hdr[..4] != macho::MH_MAGIC_64.to_le_bytes() {
        return Ok(0);
    }
    let ncmds = read_u32_le(&hdr, offset_of!(MachHeader64<LittleEndian>, ncmds))?;
    let sizeofcmds =
        read_u32_le(&hdr, offset_of!(MachHeader64<LittleEndian>, sizeofcmds))? as usize;
    if sizeofcmds > MAX_MACHO_CMDS_SIZE || (MACHO_HEADER_SIZE + sizeofcmds) as u64 > file_len {
        return Ok(0);
    }
    let mut cmds = vec![0u8; sizeofcmds];
    reader
        .read_exact(&mut cmds)
        .context("reading Mach-O load commands")?;
    let Ok(layout) = scan_macho_cmds(
        &cmds,
        ncmds,
        usize::try_from(file_len).unwrap_or(usize::MAX),
    ) else {
        return Ok(0);
    };
    Ok(layout
        .code_sig
        .map(|sig| sig.dataoff as u64)
        .filter(|&off| off > 0 && off <= file_len)
        .unwrap_or(file_len))
}

fn open_current_exe() -> anyhow::Result<File> {
    #[cfg(target_os = "linux")]
    {
        File::open("/proc/self/exe").context("opening /proc/self/exe")
    }
    #[cfg(not(target_os = "linux"))]
    {
        let exe = std::env::current_exe().context("locating current executable")?;
        File::open(&exe).with_context(|| format!("opening current executable {}", exe.display()))
    }
}

fn locate_in_reader<R: Read + Seek>(
    reader: &mut R,
    end: u64,
    file_len: u64,
) -> anyhow::Result<Option<Range<u64>>> {
    if end < TRAILER_LEN as u64 || end > file_len {
        return Ok(None);
    }
    reader
        .seek(SeekFrom::Start(end - TRAILER_LEN as u64))
        .context("seeking to embedded bundle trailer")?;
    let mut trailer = [0u8; TRAILER_LEN];
    reader
        .read_exact(&mut trailer)
        .context("reading embedded bundle trailer")?;
    if &trailer[8..] != TRAILER_MAGIC {
        return Ok(None);
    }
    let len = u64::from_le_bytes(trailer[..8].try_into().expect("8-byte trailer length"));
    if len < MAGIC.len() as u64 || len > MAX_EMBEDDED_BYTES {
        return Ok(None);
    }
    let Some(start) = (end - TRAILER_LEN as u64).checked_sub(len) else {
        return Ok(None);
    };
    reader
        .seek(SeekFrom::Start(start))
        .context("seeking to embedded bundle magic")?;
    let mut magic = [0u8; 16];
    reader
        .read_exact(&mut magic)
        .context("reading embedded bundle magic")?;
    if &magic != MAGIC {
        return Ok(None);
    }
    Ok(Some(start..start + len))
}

fn locate_in_file(file: &mut File) -> anyhow::Result<Option<Range<u64>>> {
    let file_len = file
        .metadata()
        .context("reading current executable metadata")?
        .len();
    #[cfg(target_os = "macos")]
    let end = macho_trailer_end_from_reader(file, file_len)?;
    #[cfg(not(target_os = "macos"))]
    let end = file_len;
    locate_in_reader(file, end, file_len)
}

fn segname_eq(raw: &[u8], expected: &[u8]) -> bool {
    let trimmed = raw
        .iter()
        .position(|&b| b == 0)
        .map_or(raw, |idx| &raw[..idx]);
    trimmed == expected
}

fn read_u32_le(buf: &[u8], off: usize) -> anyhow::Result<u32> {
    let slice: [u8; 4] = buf
        .get(off..off + 4)
        .ok_or_else(|| anyhow::anyhow!("unexpected EOF reading u32"))?
        .try_into()?;
    Ok(u32::from_le_bytes(slice))
}

fn read_u64_le(buf: &[u8], off: usize) -> anyhow::Result<u64> {
    let slice: [u8; 8] = buf
        .get(off..off + 8)
        .ok_or_else(|| anyhow::anyhow!("unexpected EOF reading u64"))?
        .try_into()?;
    Ok(u64::from_le_bytes(slice))
}

fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_bundle(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(MAGIC.len() + body.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(body);
        out
    }

    fn minimal_elf64() -> Vec<u8> {
        let mut elf = vec![0u8; 128];
        elf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        elf[4] = 2; // ELFCLASS64
        elf[5] = 1; // ELFDATA2LSB
        elf[6] = 1; // EV_CURRENT
        elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        elf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        elf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        elf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        elf
    }

    fn minimal_macho64(with_code_signature: bool) -> Vec<u8> {
        // Layout:
        // [0x0000..0x4000] __TEXT (Mach-O header + load commands + padding + dummy text)
        // [0x4000..0x4020] __LINKEDIT string table (32 bytes, 16-byte aligned)
        // [0x4020..0x4060] optional old LC_CODE_SIGNATURE (64 bytes)
        let text_size = 0x4000usize;
        let linkedit_off = text_size;
        let str_size = 32usize;
        let old_sig_off = linkedit_off + str_size;
        let old_sig_size = if with_code_signature { 64usize } else { 0usize };
        let total_size = old_sig_off + old_sig_size;

        let mut buf = vec![0u8; total_size];
        let ncmds = if with_code_signature { 4u32 } else { 3u32 };
        let sizeofcmds = (MACHO_SEGMENT_SIZE
            + MACHO_SECTION_SIZE
            + MACHO_SEGMENT_SIZE
            + MACHO_SYMTAB_SIZE
            + if with_code_signature {
                MACHO_LINKEDIT_DATA_SIZE
            } else {
                0
            }) as u32;

        // MachHeader64
        write_u32_le(&mut buf, 0, macho::MH_MAGIC_64);
        write_u32_le(&mut buf, 4, macho::CPU_TYPE_ARM64.0);
        write_u32_le(&mut buf, 12, macho::MH_EXECUTE.0);
        write_u32_le(&mut buf, 16, ncmds);
        write_u32_le(&mut buf, 20, sizeofcmds);

        let mut off = MACHO_HEADER_SIZE;

        // 1. __TEXT segment with 1 section starting at 0x1000 (leaves header padding)
        let text_cmd_size = (MACHO_SEGMENT_SIZE + MACHO_SECTION_SIZE) as u32;
        write_u32_le(&mut buf, off, macho::LC_SEGMENT_64.0);
        write_u32_le(&mut buf, off + 4, text_cmd_size);
        buf[off + 8..off + 14].copy_from_slice(b"__TEXT");
        write_u64_le(&mut buf, off + 24, 0x1_0000_0000); // vmaddr
        write_u64_le(&mut buf, off + 32, text_size as u64); // vmsize
        write_u64_le(&mut buf, off + 40, 0); // fileoff
        write_u64_le(&mut buf, off + 48, text_size as u64); // filesize
        write_u32_le(&mut buf, off + 56, 5); // maxprot
        write_u32_le(&mut buf, off + 60, 5); // initprot
        write_u32_le(&mut buf, off + 64, 1); // nsects
        let sec = off + MACHO_SEGMENT_SIZE;
        buf[sec..sec + 6].copy_from_slice(b"__text");
        buf[sec + 16..sec + 22].copy_from_slice(b"__TEXT");
        write_u64_le(&mut buf, sec + 32, 0x1_0000_1000); // addr
        write_u64_le(&mut buf, sec + 40, 0x100); // size
        write_u32_le(&mut buf, sec + 48, 0x1000); // offset
        off += text_cmd_size as usize;

        // 2. __LINKEDIT segment
        write_u32_le(&mut buf, off, macho::LC_SEGMENT_64.0);
        write_u32_le(&mut buf, off + 4, MACHO_SEGMENT_SIZE as u32);
        buf[off + 8..off + 18].copy_from_slice(b"__LINKEDIT");
        write_u64_le(&mut buf, off + 24, 0x1_0000_4000); // vmaddr
        write_u64_le(&mut buf, off + 32, 0x4000); // vmsize
        write_u64_le(&mut buf, off + 40, linkedit_off as u64); // fileoff
        write_u64_le(&mut buf, off + 48, (str_size + old_sig_size) as u64); // filesize
        write_u32_le(&mut buf, off + 56, 1); // maxprot
        write_u32_le(&mut buf, off + 60, 1); // initprot
        off += MACHO_SEGMENT_SIZE;

        // 3. LC_SYMTAB pointing to the 32-byte string table at linkedit_off
        write_u32_le(&mut buf, off, macho::LC_SYMTAB.0);
        write_u32_le(&mut buf, off + 4, MACHO_SYMTAB_SIZE as u32);
        write_u32_le(&mut buf, off + 16, linkedit_off as u32); // stroff
        write_u32_le(&mut buf, off + 20, str_size as u32); // strsize
        off += MACHO_SYMTAB_SIZE;

        // 4. Optional LC_CODE_SIGNATURE
        if with_code_signature {
            write_u32_le(&mut buf, off, macho::LC_CODE_SIGNATURE.0);
            write_u32_le(&mut buf, off + 4, MACHO_LINKEDIT_DATA_SIZE as u32);
            write_u32_le(&mut buf, off + 8, old_sig_off as u32);
            write_u32_le(&mut buf, off + 12, old_sig_size as u32);
        }

        buf
    }

    fn verify_macho_code_signature(packed: &[u8]) {
        assert!(
            MachOFile64::<Endianness>::parse(packed).is_ok(),
            "packed Mach-O must remain valid for object::MachOFile64"
        );
        let ncmds = read_u32_le(packed, 16).unwrap();
        let sizeofcmds = read_u32_le(packed, 20).unwrap() as usize;
        let mut off = MACHO_HEADER_SIZE;
        let mut sig = None;
        let mut linkedit = None;
        let mut symtab = None;
        for _ in 0..ncmds {
            let cmd = LoadCommandType(read_u32_le(packed, off).unwrap());
            let cmdsize = read_u32_le(packed, off + 4).unwrap() as usize;
            match cmd {
                macho::LC_CODE_SIGNATURE => {
                    sig = Some((
                        read_u32_le(packed, off + 8).unwrap() as usize,
                        read_u32_le(packed, off + 12).unwrap() as usize,
                    ));
                }
                macho::LC_SEGMENT_64 if segname_eq(&packed[off + 8..off + 24], b"__LINKEDIT") => {
                    linkedit = Some((
                        read_u64_le(packed, off + 32).unwrap(),
                        read_u64_le(packed, off + 40).unwrap(),
                        read_u64_le(packed, off + 48).unwrap(),
                    ));
                }
                macho::LC_SYMTAB => {
                    symtab = Some((
                        read_u32_le(packed, off + 16).unwrap() as usize,
                        read_u32_le(packed, off + 20).unwrap() as usize,
                    ));
                }
                _ => {}
            }
            off += cmdsize;
        }
        assert_eq!(off, MACHO_HEADER_SIZE + sizeofcmds);

        let (sig_off, sig_size) = sig.expect("LC_CODE_SIGNATURE must be present");
        assert_eq!(
            sig_off % 16,
            0,
            "LC_CODE_SIGNATURE dataoff must be 16-byte aligned"
        );
        assert_eq!(sig_off + sig_size, packed.len());

        let (vmsize, fileoff, filesize) = linkedit.expect("__LINKEDIT must be present");
        assert_eq!(fileoff, 0x4000, "__LINKEDIT fileoff must not move");
        assert_eq!(filesize, (packed.len() - 0x4000) as u64);
        assert!(vmsize >= filesize && vmsize % MACHO_PAGE_SIZE == 0);

        let (stroff, strsize) = symtab.expect("LC_SYMTAB must be present");
        assert_eq!(stroff, 0x4000);
        assert_eq!(stroff + strsize, sig_off);

        // Verify SuperBlob, CodeDirectory header, and every per-page SHA-256 hash.
        let sb = &packed[sig_off..];
        assert_eq!(
            u32::from_be_bytes(sb[0..4].try_into().unwrap()),
            CSMAGIC_EMBEDDED_SIGNATURE
        );
        assert_eq!(
            u32::from_be_bytes(sb[4..8].try_into().unwrap()) as usize,
            sig_size
        );
        assert_eq!(u32::from_be_bytes(sb[8..12].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_be_bytes(sb[12..16].try_into().unwrap()),
            CSSLOT_CODEDIRECTORY
        );
        assert_eq!(u32::from_be_bytes(sb[16..20].try_into().unwrap()), 20);

        let cd = &sb[20..];
        assert_eq!(
            u32::from_be_bytes(cd[0..4].try_into().unwrap()),
            CSMAGIC_CODEDIRECTORY
        );
        assert_eq!(
            u32::from_be_bytes(cd[8..12].try_into().unwrap()),
            CS_CD_VERSION
        );
        assert_eq!(
            u32::from_be_bytes(cd[12..16].try_into().unwrap()),
            CS_ADHOC | CS_LINKER_SIGNED
        );
        let hash_off = u32::from_be_bytes(cd[16..20].try_into().unwrap()) as usize;
        let ident_off = u32::from_be_bytes(cd[20..24].try_into().unwrap()) as usize;
        let n_slots = u32::from_be_bytes(cd[28..32].try_into().unwrap()) as usize;
        let code_limit = u32::from_be_bytes(cd[32..36].try_into().unwrap()) as usize;
        assert_eq!(ident_off, CS_CODE_DIRECTORY_SIZE);
        assert_eq!(&cd[ident_off..hash_off], CS_IDENT);
        assert_eq!(code_limit, sig_off);
        assert_eq!(n_slots, sig_off.div_ceil(CS_PAGE_SIZE));

        for slot in 0..n_slots {
            let start = slot * CS_PAGE_SIZE;
            let end = (start + CS_PAGE_SIZE).min(sig_off);
            let want = Sha256::digest(&packed[start..end]);
            let got = &cd[hash_off + slot * 32..hash_off + (slot + 1) * 32];
            assert_eq!(got, want.as_slice(), "SHA-256 mismatch on page {slot}");
        }
    }

    #[test]
    fn embed_and_extract_round_trip_cases() {
        struct Case {
            name: &'static str,
            base: Vec<u8>,
            payload_len: usize,
            is_macho: bool,
        }
        let cases = [
            Case {
                name: "elf64 embeds and extracts trailer cleanly",
                base: minimal_elf64(),
                payload_len: 37,
                is_macho: false,
            },
            Case {
                name: "macho64 arm64 with existing signature embeds and signs",
                base: minimal_macho64(true),
                payload_len: 5003,
                is_macho: true,
            },
            Case {
                name: "macho64 arm64 without signature adds LC_CODE_SIGNATURE and signs",
                base: minimal_macho64(false),
                payload_len: 17,
                is_macho: true,
            },
        ];

        for case in cases {
            let bundle = fake_bundle(&vec![0x5a; case.payload_len]);
            let base = BaseBinary::parse(case.base.clone()).expect(case.name);
            let packed =
                embed_bytes_with_format(&base.bytes, base.format, &bundle).expect(case.name);
            assert!(
                BaseBinary::parse(packed.clone()).is_err(),
                "{}: packed binary must be rejected as already embedded",
                case.name
            );
            let extracted_range = extract_range_with_format(&packed, base.format).expect(case.name);
            assert_eq!(&packed[extracted_range], bundle.as_slice(), "{}", case.name);
            if case.is_macho {
                verify_macho_code_signature(&packed);
                let mut cursor = std::io::Cursor::new(packed.as_slice());
                let end = macho_trailer_end_from_reader(&mut cursor, packed.len() as u64)
                    .expect(case.name);
                let range = locate_in_reader(&mut cursor, end, packed.len() as u64)
                    .expect(case.name)
                    .expect(case.name);
                assert_eq!(
                    &packed[range.start as usize..range.end as usize],
                    bundle.as_slice(),
                    "{}",
                    case.name
                );
            } else {
                assert!(
                    ElfFile64::<Endianness>::parse(&packed).is_ok(),
                    "{}",
                    case.name
                );
                let mut cursor = std::io::Cursor::new(packed.as_slice());
                let range = locate_in_reader(&mut cursor, packed.len() as u64, packed.len() as u64)
                    .expect(case.name)
                    .expect(case.name);
                assert_eq!(
                    &packed[range.start as usize..range.end as usize],
                    bundle.as_slice(),
                    "{}",
                    case.name
                );
            }
        }
    }

    #[test]
    fn macho_resign_with_larger_signature_preserves_embedded_bundle() {
        let base = BaseBinary::parse(minimal_macho64(true)).unwrap();
        let bundle = fake_bundle(b"developer-id-resign-check");
        let mut packed = embed_bytes_with_format(&base.bytes, base.format, &bundle).unwrap();

        // Simulate `codesign --force --sign "Developer ID..."` replacing bytes at dataoff..
        // with a larger CMS signature while keeping dataoff unchanged.
        let mut cursor = Cursor::new(packed.as_slice());
        let sig_off =
            macho_trailer_end_from_reader(&mut cursor, packed.len() as u64).unwrap() as usize;
        let larger_sig = vec![0xee; 4096];
        packed.truncate(sig_off);
        packed.extend_from_slice(&larger_sig);
        let new_len = packed.len();

        let ncmds = read_u32_le(&packed, 16).unwrap();
        let mut off = MACHO_HEADER_SIZE;
        for _ in 0..ncmds {
            let cmd = LoadCommandType(read_u32_le(&packed, off).unwrap());
            let cmdsize = read_u32_le(&packed, off + 4).unwrap() as usize;
            if cmd == macho::LC_CODE_SIGNATURE {
                write_u32_le(&mut packed, off + 12, larger_sig.len() as u32);
            } else if cmd == macho::LC_SEGMENT_64
                && segname_eq(&packed[off + 8..off + 24], b"__LINKEDIT")
            {
                let fileoff = read_u64_le(&packed, off + 40).unwrap();
                let filesize = new_len as u64 - fileoff;
                write_u64_le(&mut packed, off + 32, filesize.next_multiple_of(0x4000));
                write_u64_le(&mut packed, off + 48, filesize);
            }
            off += cmdsize;
        }

        let range = extract_range_with_format(&packed, BinaryFormat::MachO64).unwrap();
        assert_eq!(&packed[range], bundle.as_slice());
    }

    #[test]
    fn base_binary_parse_rejects_malformed_and_fake_trailer_inputs() {
        let mut bad_elf = vec![0u8; 64];
        bad_elf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        bad_elf[4] = 2;
        bad_elf[5] = 1;
        bad_elf[32..40].copy_from_slice(&(u64::MAX - 10).to_le_bytes());
        bad_elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        bad_elf[56..58].copy_from_slice(&1u16.to_le_bytes());

        let mut elf_wrong_magic = minimal_elf64();
        elf_wrong_magic.extend_from_slice(b"NOT_A_BUNDLE_000");
        elf_wrong_magic.extend_from_slice(&16u64.to_le_bytes());
        elf_wrong_magic.extend_from_slice(TRAILER_MAGIC);

        let mut elf_huge_len = minimal_elf64();
        elf_huge_len.extend_from_slice(&u64::MAX.to_le_bytes());
        elf_huge_len.extend_from_slice(TRAILER_MAGIC);

        struct Case {
            name: &'static str,
            bytes: Vec<u8>,
            valid_clean_base: bool,
        }
        let cases = [
            Case {
                name: "empty buffer",
                bytes: Vec::new(),
                valid_clean_base: false,
            },
            Case {
                name: "non-executable bytes",
                bytes: b"not an executable".to_vec(),
                valid_clean_base: false,
            },
            Case {
                name: "malformed ELF64 with overflowing e_phoff",
                bytes: bad_elf,
                valid_clean_base: false,
            },
            Case {
                name: "ELF64 trailer with wrong bundle magic is ignored as non-bundle",
                bytes: elf_wrong_magic,
                valid_clean_base: true,
            },
            Case {
                name: "ELF64 trailer with overflowing bundle length is ignored as non-bundle",
                bytes: elf_huge_len,
                valid_clean_base: true,
            },
        ];
        for case in cases {
            assert_eq!(
                BaseBinary::parse(case.bytes).is_ok(),
                case.valid_clean_base,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn embed_macho_rejects_linkedit_offset_past_binary_size() {
        let mut base = minimal_macho64(false);
        let ncmds = read_u32_le(&base, 16).unwrap();
        let mut off = MACHO_HEADER_SIZE;
        let mut patched = false;
        for _ in 0..ncmds {
            let cmd = LoadCommandType(read_u32_le(&base, off).unwrap());
            let cmdsize = read_u32_le(&base, off + 4).unwrap() as usize;
            if cmd == macho::LC_SEGMENT_64 && segname_eq(&base[off + 8..off + 24], b"__LINKEDIT") {
                let bad_off = base.len() as u64 + 65_536;
                write_u64_le(&mut base, off + 40, bad_off);
                patched = true;
            }
            off += cmdsize;
        }
        assert!(patched);
        let bundle = fake_bundle(b"hi");
        let err = embed_bytes_with_format(&base, BinaryFormat::MachO64, &bundle)
            .expect_err("must reject out-of-range __LINKEDIT");
        assert!(
            err.to_string().contains("__LINKEDIT"),
            "unexpected error: {err}"
        );
    }
}
