use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, bail};

use crate::SECTION_NAME;
use crate::archive::{Bundle, decode};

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

    let tmp_name = format!(
        ".{}.tmp-{}",
        output
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("rapira"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    {
        let mut f = fs::File::create(&tmp_path)
            .with_context(|| format!("creating temporary output {}", tmp_path.display()))?;
        f.write_all(&out_bytes)
            .with_context(|| format!("writing packed binary {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("syncing packed binary {}", tmp_path.display()))?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("setting executable bit on {}", tmp_path.display()))?;
    }

    fs::rename(&tmp_path, output).with_context(|| {
        let _ = fs::remove_file(&tmp_path);
        format!("moving packed binary to {}", output.display())
    })?;
    Ok(())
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
