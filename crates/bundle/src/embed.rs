use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use object::read::elf::{ElfFile64, ProgramHeader};
use object::read::macho::MachOFile64;
use object::{Endianness, Object, ObjectSection};

use crate::SECTION_NAME;
use crate::archive::{Bundle, decode};

const ELF_NOTE_TYPE_SECTION_DATA: u32 = 0x5355_4901;

static EMBED_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard {
    path: PathBuf,
    active: bool,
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
    } else {
        bail!("unsupported base binary format (expected 64-bit ELF or Mach-O)");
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
            Ok(f) => {
                break (
                    f,
                    TempFileGuard {
                        path: tmp_path,
                        active: true,
                    },
                );
            }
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

    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&guard.path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("setting executable bit on {}", guard.path.display()))?;

    fs::rename(&guard.path, output)
        .with_context(|| format!("moving packed binary to {}", output.display()))?;
    guard.active = false;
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

fn elf_has_section(bytes: &[u8], section_name: &str) -> bool {
    let Ok(elf) = ElfFile64::<Endianness>::parse(bytes) else {
        return false;
    };
    let endian = elf.endian();
    for ph in elf.elf_program_headers() {
        let Ok(Some(mut notes)) = ph.notes(endian, bytes) else {
            continue;
        };
        while let Ok(Some(note)) = notes.next() {
            let desc = note.desc();
            if note.n_type(endian) == ELF_NOTE_TYPE_SECTION_DATA
                && note.name() == b"SUI"
                && let Some(len_bytes) = desc.get(..2).and_then(|s| s.try_into().ok())
                && desc.get(2..2 + usize::from(u16::from_le_bytes(len_bytes)))
                    == Some(section_name.as_bytes())
            {
                return true;
            }
        }
    }
    false
}

fn macho_has_section(bytes: &[u8], section_name: &str) -> bool {
    let Ok(macho) = MachOFile64::<Endianness>::parse(bytes) else {
        return false;
    };
    macho
        .sections()
        .any(|s| s.segment_name() == Ok(Some("__SUI")) && s.name() == Ok(section_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_has_embedded_bundle_rejects_malformed_inputs() {
        let mut bad_elf = vec![0u8; 64];
        bad_elf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        bad_elf[4] = 2;
        bad_elf[5] = 1;
        bad_elf[32..40].copy_from_slice(&(u64::MAX - 10).to_le_bytes());
        bad_elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        bad_elf[56..58].copy_from_slice(&1u16.to_le_bytes());

        struct Case {
            name: &'static str,
            bytes: Vec<u8>,
        }
        let cases = [
            Case {
                name: "empty buffer",
                bytes: Vec::new(),
            },
            Case {
                name: "non-executable bytes",
                bytes: b"not an executable".to_vec(),
            },
            Case {
                name: "malformed ELF64 with overflowing e_phoff",
                bytes: bad_elf,
            },
        ];
        for case in cases {
            assert!(!binary_has_embedded_bundle(&case.bytes), "{}", case.name);
        }
    }
}
