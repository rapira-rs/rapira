use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};

use crate::SECTION_NAME;
use crate::archive::{Bundle, decode};

const ELF_NOTE_TYPE_SECTION_DATA: u32 = 0x5355_4901;
const PT_NOTE: u32 = 4;
const LC_SEGMENT_64: u32 = 0x19;
const MACHO_CPU_TYPE_ARM64: u32 = 0x0100_000c;

/// Builds libsui's 16-byte Intel macOS trailer sentinel at runtime so it never appears
/// as a contiguous literal inside an unbundled executable.
fn intel_mac_sentinel() -> [u8; 16] {
    let rev_prefix = std::hint::black_box(*b">~atad-ius~<");
    let magic = std::hint::black_box(0xDEAD_BEEFu32);
    let mut out = [0u8; 16];
    for (i, &b) in rev_prefix.iter().rev().enumerate() {
        out[i] = b;
    }
    out[12..16].copy_from_slice(&magic.to_le_bytes());
    out
}

static EMBED_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Embeds `bundle_bytes` into a copy of `base_binary` and writes the packed executable atomically to `output`.
pub fn embed_into_binary(
    base_binary: &[u8],
    bundle_bytes: &[u8],
    output: &Path,
) -> anyhow::Result<()> {
    let mut out_bytes = Vec::with_capacity(base_binary.len() + bundle_bytes.len() + 65536);

    if libsui::utils::is_elf(base_binary) {
        libsui::Elf::new(base_binary)
            .append(SECTION_NAME, bundle_bytes, &mut out_bytes)
            .map_err(|e| anyhow::anyhow!("embedding bundle into ELF binary: {e}"))?;
    } else if libsui::utils::is_macho(base_binary) {
        libsui::Macho::from(base_binary.to_vec())
            .map_err(|e| anyhow::anyhow!("parsing Mach-O binary: {e}"))?
            .write_section(SECTION_NAME, bundle_bytes.to_vec())
            .map_err(|e| anyhow::anyhow!("adding Mach-O section: {e}"))?
            .build_and_sign(&mut out_bytes)
            .map_err(|e| anyhow::anyhow!("signing packed Mach-O binary: {e}"))?;
    } else if libsui::utils::is_pe(base_binary) {
        libsui::PortableExecutable::from(base_binary)
            .map_err(|e| anyhow::anyhow!("parsing PE binary: {e}"))?
            .write_resource(SECTION_NAME, bundle_bytes.to_vec())
            .map_err(|e| anyhow::anyhow!("adding PE resource: {e}"))?
            .build(&mut out_bytes)
            .map_err(|e| anyhow::anyhow!("building packed PE binary: {e}"))?;
    } else {
        bail!("unsupported base binary format (expected 64-bit ELF, Mach-O, or PE)");
    }

    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("creating output directory {}", parent.display()))?;

    let base_name = output
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("rapira");
    let pid = std::process::id();
    let (mut file, mut guard) = loop {
        let seq = EMBED_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{base_name}.tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(f) => break (f, TempFileGuard::new(tmp_path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("creating temporary output {}", tmp_path.display()));
            }
        }
    };

    file.write_all(&out_bytes)
        .with_context(|| format!("writing packed binary {}", guard.path.display()))?;
    file.sync_all()
        .with_context(|| format!("syncing packed binary {}", guard.path.display()))?;
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&guard.path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("setting executable bit on {}", guard.path.display()))?;
    }

    fs::rename(&guard.path, output)
        .with_context(|| format!("moving packed binary to {}", output.display()))?;
    guard.disarm();
    Ok(())
}

/// Returns `true` when `bytes` already contains an embedded `SECTION_NAME` bundle written by `libsui`.
pub fn binary_has_embedded_bundle(bytes: &[u8]) -> bool {
    if libsui::utils::is_elf(bytes) {
        return elf_has_section(bytes, SECTION_NAME);
    }
    if libsui::utils::is_macho(bytes) {
        return macho_has_section(bytes, SECTION_NAME);
    }
    if libsui::utils::is_pe(bytes) {
        return pe_has_resource(bytes, SECTION_NAME);
    }
    false
}

/// Returns `true` when the currently running executable already carries an embedded bundle.
pub fn has_embedded_bundle() -> anyhow::Result<bool> {
    Ok(libsui::find_section(SECTION_NAME)
        .context("inspecting executable for embedded bundle")?
        .is_some())
}

/// Loads and verifies the embedded bundle from the currently running executable, if present.
pub fn load_embedded() -> anyhow::Result<Option<Bundle>> {
    let Some(bytes) = libsui::find_section(SECTION_NAME)
        .context("reading embedded bundle section from executable")?
    else {
        return Ok(None);
    };
    decode(bytes).map(Some)
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(off..off + 2)?.try_into().ok()?,
    ))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(off..off + 4)?.try_into().ok()?,
    ))
}

fn read_u64_le(bytes: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(off..off + 8)?.try_into().ok()?,
    ))
}

fn trim_nul(raw: &[u8]) -> &[u8] {
    match raw.iter().position(|&b| b == 0) {
        Some(idx) => &raw[..idx],
        None => raw,
    }
}

fn elf_has_section(bytes: &[u8], section_name: &str) -> bool {
    // ELF64 little-endian header layout.
    if bytes.len() < 64 || bytes[4] != 2 || bytes[5] != 1 {
        return false;
    }
    let Some(e_phoff) = read_u64_le(bytes, 32).and_then(|v| usize::try_from(v).ok()) else {
        return false;
    };
    let Some(e_phentsize) = read_u16_le(bytes, 54).map(usize::from) else {
        return false;
    };
    let Some(e_phnum) = read_u16_le(bytes, 56).map(usize::from) else {
        return false;
    };
    if e_phentsize < 56 {
        return false;
    }

    for i in 0..e_phnum {
        let Some(ph_off) = i
            .checked_mul(e_phentsize)
            .and_then(|d| e_phoff.checked_add(d))
        else {
            break;
        };
        let Some(ph_end) = ph_off.checked_add(56) else {
            break;
        };
        let Some(ph) = bytes.get(ph_off..ph_end) else {
            break;
        };
        if read_u32_le(ph, 0) != Some(PT_NOTE) {
            continue;
        }
        let Some(p_offset) = read_u64_le(ph, 8).and_then(|v| usize::try_from(v).ok()) else {
            continue;
        };
        let Some(p_filesz) = read_u64_le(ph, 32).and_then(|v| usize::try_from(v).ok()) else {
            continue;
        };
        let Some(note_end) = p_offset.checked_add(p_filesz) else {
            continue;
        };
        let Some(mut cur) = bytes.get(p_offset..note_end) else {
            continue;
        };

        while cur.len() >= 12 {
            let Some(namesz) = read_u32_le(cur, 0).map(|v| v as usize) else {
                break;
            };
            let Some(descsz) = read_u32_le(cur, 4).map(|v| v as usize) else {
                break;
            };
            let Some(n_type) = read_u32_le(cur, 8) else {
                break;
            };
            let name_padded = namesz.checked_add(3).map(|n| n & !3);
            let desc_padded = descsz.checked_add(3).map(|n| n & !3);
            let (Some(name_padded), Some(desc_padded)) = (name_padded, desc_padded) else {
                break;
            };
            let Some(desc_start) = 12usize.checked_add(name_padded) else {
                break;
            };
            let Some(next_off) = desc_start.checked_add(desc_padded) else {
                break;
            };
            if next_off > cur.len() {
                break;
            }
            let name = &cur[12..12 + namesz];
            let desc = &cur[desc_start..desc_start + descsz];
            if n_type == ELF_NOTE_TYPE_SECTION_DATA
                && trim_nul(name) == b"SUI"
                && let Some(name_len) = read_u16_le(desc, 0).map(usize::from)
                && desc.get(2..2 + name_len) == Some(section_name.as_bytes())
            {
                return true;
            }
            cur = &cur[next_off..];
        }
    }
    false
}

fn macho_has_section(bytes: &[u8], section_name: &str) -> bool {
    if bytes.len() < 32 {
        return false;
    }
    let Some(cputype) = read_u32_le(bytes, 4) else {
        return false;
    };
    if cputype != MACHO_CPU_TYPE_ARM64 {
        // Intel macOS stores payload at EOF preceded by libsui's 16-byte sentinel and a u64 LE length.
        let sentinel = intel_mac_sentinel();
        let Some(pos) = bytes
            .windows(sentinel.len())
            .rposition(|w| w == sentinel.as_slice())
        else {
            return false;
        };
        let Some(len_off) = pos.checked_add(sentinel.len()) else {
            return false;
        };
        let Some(len) = read_u64_le(bytes, len_off).and_then(|v| usize::try_from(v).ok()) else {
            return false;
        };
        let Some(payload_off) = len_off.checked_add(8) else {
            return false;
        };
        return bytes
            .len()
            .checked_sub(payload_off)
            .is_some_and(|avail| len <= avail);
    }

    let Some(ncmds) = read_u32_le(bytes, 16) else {
        return false;
    };
    let Some(sizeofcmds) = read_u32_le(bytes, 20).map(|v| v as usize) else {
        return false;
    };
    let Some(cmds_end) = 32usize.checked_add(sizeofcmds) else {
        return false;
    };
    if cmds_end > bytes.len() {
        return false;
    }

    let mut off = 32usize;
    for _ in 0..ncmds {
        if off + 8 > cmds_end {
            break;
        }
        let Some(cmd) = read_u32_le(bytes, off) else {
            break;
        };
        let Some(cmdsize) = read_u32_le(bytes, off + 4).map(|v| v as usize) else {
            break;
        };
        if cmdsize < 8 || off.checked_add(cmdsize).is_none_or(|end| end > cmds_end) {
            break;
        }
        if cmd == LC_SEGMENT_64 && cmdsize >= 72 {
            let segname = trim_nul(&bytes[off + 8..off + 24]);
            if segname == b"__SUI" {
                let nsects = read_u32_le(bytes, off + 64).unwrap_or(0) as usize;
                let cmd_end = off + cmdsize;
                for s in 0..nsects {
                    let Some(sec_off) = s.checked_mul(80).and_then(|d| (off + 72).checked_add(d))
                    else {
                        break;
                    };
                    let Some(sec_end) = sec_off.checked_add(80) else {
                        break;
                    };
                    if sec_end > cmd_end {
                        break;
                    }
                    let sectname = trim_nul(&bytes[sec_off..sec_off + 16]);
                    if sectname == section_name.as_bytes() {
                        return true;
                    }
                }
            }
        }
        off += cmdsize;
    }
    false
}

fn pe_has_resource(bytes: &[u8], section_name: &str) -> bool {
    let Some(pe_off) = read_u32_le(bytes, 0x3c).map(|v| v as usize) else {
        return false;
    };
    let Some(sig_end) = pe_off.checked_add(4) else {
        return false;
    };
    if bytes.get(pe_off..sig_end) != Some(b"PE\0\0") {
        return false;
    }
    let Some(num_sections) = pe_off
        .checked_add(6)
        .and_then(|o| read_u16_le(bytes, o))
        .map(usize::from)
    else {
        return false;
    };
    let Some(opt_size) = pe_off
        .checked_add(20)
        .and_then(|o| read_u16_le(bytes, o))
        .map(usize::from)
    else {
        return false;
    };
    let Some(opt_off) = pe_off.checked_add(24) else {
        return false;
    };
    let Some(sec_table) = opt_off.checked_add(opt_size) else {
        return false;
    };
    // Optional header magic: 0x10b = PE32 (data dirs at +96), 0x20b = PE32+ (data dirs at +112).
    // Resource table is DataDirectory[2] (+16 bytes from data dirs start).
    let dd_rel = match read_u16_le(bytes, opt_off) {
        Some(0x10b) => 96usize,
        Some(0x20b) => 112usize,
        _ => return false,
    };
    if opt_size < dd_rel + 24 {
        return false;
    }
    let Some(res_dd_off) = opt_off.checked_add(dd_rel + 16) else {
        return false;
    };
    let Some(res_rva) = read_u32_le(bytes, res_dd_off) else {
        return false;
    };
    let Some(res_size) = read_u32_le(bytes, res_dd_off + 4) else {
        return false;
    };
    if res_rva == 0 || res_size < 16 {
        return false;
    }

    // Locate the section containing res_rva (handles both `.rsrc` and libsui's `.pedata`).
    let mut rsrc_bytes: Option<&[u8]> = None;
    for i in 0..num_sections {
        let Some(off) = i.checked_mul(40).and_then(|d| sec_table.checked_add(d)) else {
            break;
        };
        let Some(end) = off.checked_add(40) else {
            break;
        };
        let Some(hdr) = bytes.get(off..end) else {
            break;
        };
        let Some(vsize) = read_u32_le(hdr, 8) else {
            continue;
        };
        let Some(vaddr) = read_u32_le(hdr, 12) else {
            continue;
        };
        let Some(raw_size) = read_u32_le(hdr, 16) else {
            continue;
        };
        let Some(raw_ptr) = read_u32_le(hdr, 20).map(|v| v as usize) else {
            continue;
        };
        let span = vsize.max(raw_size);
        let Some(sec_end_rva) = vaddr.checked_add(span) else {
            continue;
        };
        if res_rva >= vaddr && res_rva < sec_end_rva {
            let delta = (res_rva - vaddr) as usize;
            let Some(start) = raw_ptr.checked_add(delta) else {
                return false;
            };
            let avail = (raw_size as usize).saturating_sub(delta);
            let len = (res_size as usize).min(avail);
            rsrc_bytes = start.checked_add(len).and_then(|e| bytes.get(start..e));
            break;
        }
    }
    let Some(rsrc) = rsrc_bytes else {
        return false;
    };

    // Walk IMAGE_RESOURCE_DIRECTORY level 1 for RT_RCDATA (type ID 10), then level 2 by name.
    let Some(l1_named) = read_u16_le(rsrc, 12).map(usize::from) else {
        return false;
    };
    let Some(l1_ids) = read_u16_le(rsrc, 14).map(usize::from) else {
        return false;
    };
    let mut rcdata_dir_off: Option<usize> = None;
    for idx in l1_named..l1_named.saturating_add(l1_ids) {
        let Some(ent_off) = idx.checked_mul(8).and_then(|d| 16usize.checked_add(d)) else {
            break;
        };
        let Some(id) = read_u32_le(rsrc, ent_off) else {
            break;
        };
        let Some(val) = read_u32_le(rsrc, ent_off + 4) else {
            break;
        };
        if id == 10 && (val & 0x8000_0000) != 0 {
            rcdata_dir_off = Some((val & 0x7fff_ffff) as usize);
            break;
        }
    }
    let Some(l2_off) = rcdata_dir_off else {
        return false;
    };
    let Some(l2_named) = l2_off
        .checked_add(12)
        .and_then(|o| read_u16_le(rsrc, o))
        .map(usize::from)
    else {
        return false;
    };
    let target_utf16: Vec<u16> = section_name.to_uppercase().encode_utf16().collect();
    for idx in 0..l2_named {
        let Some(ent_off) = idx
            .checked_mul(8)
            .and_then(|d| l2_off.checked_add(16).and_then(|b| b.checked_add(d)))
        else {
            break;
        };
        let Some(name_field) = read_u32_le(rsrc, ent_off) else {
            break;
        };
        if (name_field & 0x8000_0000) == 0 {
            continue;
        }
        let name_off = (name_field & 0x7fff_ffff) as usize;
        let Some(char_len) = read_u16_le(rsrc, name_off).map(usize::from) else {
            continue;
        };
        if char_len != target_utf16.len() {
            continue;
        }
        let Some(str_start) = name_off.checked_add(2) else {
            continue;
        };
        let Some(str_end) = char_len
            .checked_mul(2)
            .and_then(|n| str_start.checked_add(n))
        else {
            continue;
        };
        let Some(raw_units) = rsrc.get(str_start..str_end) else {
            continue;
        };
        let matches = raw_units
            .as_chunks::<2>()
            .0
            .iter()
            .zip(target_utf16.iter())
            .all(|(&c, &want)| u16::from_le_bytes(c) == want);
        if matches {
            return true;
        }
    }
    false
}
