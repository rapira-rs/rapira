use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::VIRTUAL_ROOT;
use crate::vfs::{Vfs, VfsLookup, VfsNode};

pub const MAGIC: &[u8; 16] = b"RAPIRA_BUNDLE\0\0\0";
pub const FORMAT_VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound on uncompressed bundle payload size (1 GiB).
pub const MAX_PAYLOAD_BYTES: u64 = 1024 * 1024 * 1024;

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Options for packing a directory into a Rapira bundle.
#[derive(Debug, Clone)]
pub struct PackOptions {
    /// Relative path to `rapira.toml` inside the application directory.
    pub config: String,
    /// Optional relative path to `php.ini` inside the application directory.
    pub php_ini: Option<String>,
    /// Zstd compression level (1..=22).
    pub compression_level: i32,
    /// Optional output path to skip if it lies inside the packed directory.
    pub skip_output: Option<PathBuf>,
}

impl Default for PackOptions {
    fn default() -> Self {
        Self {
            config: "rapira.toml".to_string(),
            php_ini: None,
            compression_level: 3,
            skip_output: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub root: String,
    pub config: String,
    pub php_ini: Option<String>,
    pub created_at: u64,
    pub payload_sha256: String,
    pub payload_size: u64,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    #[serde(flatten)]
    pub kind: EntryKind,
    pub mode: u32,
    pub mtime: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum EntryKind {
    File {
        offset: u64,
        size: u64,
        sha256: String,
    },
    Dir,
    Symlink {
        target: String,
    },
}

/// Decoded and SHA-256 verified application bundle backed by one contiguous payload buffer.
#[derive(Debug, Clone)]
pub struct Bundle {
    pub manifest: Manifest,
    pub payload: Bytes,
}

/// Paths inside a published content-addressed extraction directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedBundle {
    pub root: PathBuf,
    pub config: PathBuf,
    pub php_ini: Option<PathBuf>,
}

/// Packs `root_dir` into a versioned zstd-compressed bundle with a SHA-256 manifest.
pub fn pack_dir(root_dir: &Path, opts: &PackOptions) -> anyhow::Result<Vec<u8>> {
    let root_canon = fs::canonicalize(root_dir)
        .with_context(|| format!("resolving application directory {}", root_dir.display()))?;
    ensure!(
        root_canon.is_dir(),
        "{} is not a directory",
        root_dir.display()
    );

    let config_rel = validate_relative_path(&opts.config)
        .with_context(|| format!("invalid config path {:?}", opts.config))?;
    let php_ini_rel = match &opts.php_ini {
        Some(path) => Some(
            validate_relative_path(path)
                .with_context(|| format!("invalid php.ini path {path:?}"))?,
        ),
        None => None,
    };

    let skip_canon = opts.skip_output.as_deref().and_then(|p| {
        let abs = std::path::absolute(p).ok()?;
        let parent = abs
            .parent()
            .and_then(|d| fs::canonicalize(d).ok())
            .unwrap_or_else(|| abs.parent().unwrap_or(Path::new("/")).to_path_buf());
        abs.file_name().map(|name| parent.join(name))
    });

    let mut raw_entries = Vec::new();
    collect_dir(&root_canon, "", skip_canon.as_deref(), &mut raw_entries)?;
    raw_entries.sort_by(|a, b| a.rel.cmp(&b.rel));

    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().max(1))
        .unwrap_or(1);

    let mut payload = Vec::new();
    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw in raw_entries {
        let kind = match raw.kind {
            RawKind::Dir => EntryKind::Dir,
            RawKind::Symlink(target) => {
                validate_symlink_target(&raw.rel, &target)?;
                EntryKind::Symlink { target }
            }
            RawKind::File(fs_path) => {
                let bytes = fs::read(&fs_path)
                    .with_context(|| format!("reading file {}", fs_path.display()))?;
                let offset = payload.len() as u64;
                let size = bytes.len() as u64;
                let sha256 = sha256_hex(&bytes);
                payload.extend_from_slice(&bytes);
                EntryKind::File {
                    offset,
                    size,
                    sha256,
                }
            }
        };
        entries.push(Entry {
            path: raw.rel,
            kind,
            mode: raw.mode,
            mtime: raw.mtime,
        });
    }

    let manifest = Manifest {
        root: VIRTUAL_ROOT.to_string(),
        config: config_rel,
        php_ini: php_ini_rel,
        created_at,
        payload_sha256: sha256_hex(&payload),
        payload_size: payload.len() as u64,
        entries,
    };

    encode(&manifest, &payload, opts.compression_level)
}

/// Encodes a validated manifest and uncompressed payload into the binary bundle format.
pub fn encode(
    manifest: &Manifest,
    payload: &[u8],
    compression_level: i32,
) -> anyhow::Result<Vec<u8>> {
    validate_manifest(manifest)?;
    ensure!(
        payload.len() as u64 == manifest.payload_size,
        "payload length {} does not match manifest payload_size {}",
        payload.len(),
        manifest.payload_size
    );

    let manifest_json = serde_json::to_vec(manifest).context("serializing bundle manifest")?;
    ensure!(
        manifest_json.len() <= MAX_MANIFEST_BYTES,
        "bundle manifest exceeds {MAX_MANIFEST_BYTES} bytes"
    );

    let compressed = zstd::stream::encode_all(payload, compression_level)
        .context("compressing bundle payload")?;

    let manifest_len = u32::try_from(manifest_json.len()).context("manifest length overflow")?;
    let payload_len =
        u64::try_from(compressed.len()).context("compressed payload length overflow")?;

    let mut out = Vec::with_capacity(MAGIC.len() + 12 + manifest_json.len() + 8 + compressed.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&manifest_len.to_le_bytes());
    out.extend_from_slice(&manifest_json);
    out.extend_from_slice(&payload_len.to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// Decodes and verifies a binary bundle, returning its manifest and uncompressed payload.
pub fn decode(data: &[u8]) -> anyhow::Result<Bundle> {
    let rest = data
        .strip_prefix(MAGIC)
        .ok_or_else(|| anyhow::anyhow!("invalid bundle magic"))?;
    let (version, rest) = take_u32_le(rest, "bundle header is truncated")?;
    ensure!(
        version == FORMAT_VERSION,
        "unsupported bundle format version {version} (expected {FORMAT_VERSION})"
    );
    let (flags, rest) = take_u32_le(rest, "bundle header is truncated")?;
    ensure!(flags == 0, "unsupported bundle flags {flags:#x}");

    let (manifest_len, rest) = take_u32_le(rest, "bundle header is truncated")?;
    let manifest_len = manifest_len as usize;
    ensure!(
        manifest_len <= MAX_MANIFEST_BYTES,
        "bundle manifest length {manifest_len} exceeds limit"
    );
    let (manifest_bytes, rest) = rest
        .split_at_checked(manifest_len)
        .ok_or_else(|| anyhow::anyhow!("bundle manifest is truncated"))?;
    let manifest: Manifest =
        serde_json::from_slice(manifest_bytes).context("parsing bundle manifest")?;

    let (payload_len_u64, compressed) = take_u64_le(rest, "bundle payload header is truncated")?;
    let payload_len = usize::try_from(payload_len_u64).context("bundle payload length overflow")?;
    ensure!(
        compressed.len() == payload_len,
        "bundle payload length mismatch"
    );

    validate_manifest(&manifest)?;

    let limit = manifest.payload_size.min(MAX_PAYLOAD_BYTES);
    let decoder =
        zstd::stream::read::Decoder::new(compressed).context("initializing bundle zstd decoder")?;
    let mut payload = Vec::with_capacity(usize::try_from(limit).unwrap_or(0).min(16 * 1024 * 1024));
    decoder
        .take(limit.saturating_add(1))
        .read_to_end(&mut payload)
        .context("decompressing bundle payload")?;
    ensure!(
        payload.len() as u64 == manifest.payload_size,
        "decompressed payload size {} does not match manifest {}",
        payload.len(),
        manifest.payload_size
    );

    let actual_sha = sha256_hex(&payload);
    ensure!(
        actual_sha == manifest.payload_sha256,
        "bundle payload SHA-256 mismatch: expected {}, got {actual_sha}",
        manifest.payload_sha256
    );

    Ok(Bundle {
        manifest,
        payload: Bytes::from(payload),
    })
}

/// Extracts a verified bundle into an immutable content-addressed directory `<dest>/<hash16>`.
/// Staging happens in a private sibling temp directory and publishes via atomic rename, so
/// concurrent runs serialize cleanly and upgrades never leave stale files from older bundles.
pub fn extract_to_dir(bundle: &Bundle, dest: &Path) -> anyhow::Result<ExtractedBundle> {
    validate_manifest(&bundle.manifest)?;
    fs::create_dir_all(dest)
        .with_context(|| format!("creating extract directory {}", dest.display()))?;

    let id = bundle_identity_hash(&bundle.manifest)?;
    let target_root = dest.join(&id[..16]);
    let make_extracted = |root: PathBuf| ExtractedBundle {
        config: root.join(&bundle.manifest.config),
        php_ini: bundle.manifest.php_ini.as_ref().map(|p| root.join(p)),
        root,
    };

    if target_root.join(&bundle.manifest.config).is_file() {
        return Ok(make_extracted(target_root));
    }

    let pid = std::process::id();
    let stage_dir = loop {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dest.join(format!(".tmp-{pid}-{seq}"));
        match fs::create_dir(&candidate) {
            Ok(()) => break candidate,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("creating staging directory {}", candidate.display())
                });
            }
        }
    };
    let mut guard = StageDirGuard {
        path: stage_dir.clone(),
        active: true,
    };

    for entry in &bundle.manifest.entries {
        if matches!(entry.kind, EntryKind::Dir) {
            fs::create_dir_all(stage_dir.join(&entry.path))
                .with_context(|| format!("creating directory {:?}", entry.path))?;
        }
    }

    for entry in &bundle.manifest.entries {
        let target = stage_dir.join(&entry.path);
        match &entry.kind {
            EntryKind::Dir => continue,
            EntryKind::File { offset, size, .. } => {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).with_context(|| {
                        format!("creating parent directory for {:?}", entry.path)
                    })?;
                }
                let start = *offset as usize;
                let end = start + *size as usize;
                let slice = bundle.payload.get(start..end).ok_or_else(|| {
                    anyhow::anyhow!("file {:?} exceeds bundle payload", entry.path)
                })?;
                // create_new catches case-insensitive collisions in a fresh staging tree.
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .with_context(|| format!("creating file {:?}", entry.path))?;
                file.write_all(slice)
                    .with_context(|| format!("writing file {:?}", entry.path))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(fs::Permissions::from_mode(entry.mode & 0o777))
                        .with_context(|| format!("setting permissions on {:?}", entry.path))?;
                }
            }
            EntryKind::Symlink {
                target: link_target,
            } => {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).with_context(|| {
                        format!("creating parent directory for {:?}", entry.path)
                    })?;
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(link_target, &target).with_context(|| {
                    format!("creating symlink {:?} -> {link_target}", entry.path)
                })?;
                #[cfg(not(unix))]
                bail!(
                    "symlinks are not supported during extraction on this platform: {}",
                    entry.path
                );
            }
        }
    }

    match fs::rename(&stage_dir, &target_root) {
        Ok(()) => {
            guard.active = false;
            Ok(make_extracted(target_root))
        }
        // Another process published the same immutable bundle hash first.
        Err(_) if target_root.join(&bundle.manifest.config).is_file() => {
            Ok(make_extracted(target_root))
        }
        Err(e) => Err(e).with_context(|| {
            format!(
                "publishing extracted bundle {} -> {}",
                stage_dir.display(),
                target_root.display()
            )
        }),
    }
}

struct StageDirGuard {
    path: PathBuf,
    active: bool,
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub(crate) fn bundle_identity_hash(manifest: &Manifest) -> anyhow::Result<String> {
    let json = serde_json::to_vec(manifest).context("hashing bundle manifest")?;
    Ok(sha256_hex(&json))
}

fn has_windows_drive_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Validates a relative bundle path and returns its normalized form without leading slash.
pub fn validate_relative_path(raw: &str) -> anyhow::Result<String> {
    ensure!(!raw.is_empty(), "path must not be empty");
    ensure!(!raw.contains('\0'), "path must not contain NUL");
    ensure!(!raw.contains('\\'), "path must not contain backslashes");
    ensure!(!raw.starts_with('/'), "path must be relative: {raw:?}");
    ensure!(
        !has_windows_drive_prefix(raw),
        "path must not contain a drive prefix: {raw:?}"
    );

    let mut parts = Vec::new();
    for segment in raw.split('/') {
        ensure!(
            !segment.is_empty() && segment != "." && segment != "..",
            "path contains invalid segment: {raw:?}"
        );
        parts.push(segment);
    }
    Ok(parts.join("/"))
}

/// Validates that a symlink target is relative and resolves inside the bundle root.
pub fn validate_symlink_target(link_rel_path: &str, target: &str) -> anyhow::Result<()> {
    ensure!(
        !target.is_empty(),
        "symlink {link_rel_path:?} has empty target"
    );
    ensure!(
        !target.contains('\0'),
        "symlink {link_rel_path:?} target contains NUL"
    );
    ensure!(
        !target.contains('\\'),
        "symlink {link_rel_path:?} target contains backslash"
    );
    ensure!(
        !target.starts_with('/'),
        "symlink {link_rel_path:?} has absolute target {target:?}"
    );
    ensure!(
        !has_windows_drive_prefix(target),
        "symlink {link_rel_path:?} has drive-prefixed target {target:?}"
    );

    let mut stack: Vec<&str> = match link_rel_path.rsplit_once('/') {
        Some((parent, _)) => parent.split('/').collect(),
        None => Vec::new(),
    };
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                ensure!(
                    stack.pop().is_some(),
                    "symlink {link_rel_path:?} -> {target:?} escapes bundle root"
                );
            }
            seg => stack.push(seg),
        }
    }
    Ok(())
}

/// Validates every entry, offset, symlink target, and required file in `manifest`.
pub fn validate_manifest(manifest: &Manifest) -> anyhow::Result<()> {
    ensure!(
        manifest.root == VIRTUAL_ROOT,
        "unsupported virtual root {:?} (expected {VIRTUAL_ROOT:?})",
        manifest.root
    );
    ensure!(
        manifest.payload_size <= MAX_PAYLOAD_BYTES,
        "bundle payload size {} exceeds limit {MAX_PAYLOAD_BYTES}",
        manifest.payload_size
    );
    validate_relative_path(&manifest.config)?;
    if let Some(ini) = &manifest.php_ini {
        validate_relative_path(ini)?;
    }

    let mut seen = HashSet::with_capacity(manifest.entries.len());
    for entry in &manifest.entries {
        let normalized = validate_relative_path(&entry.path)?;
        ensure!(
            normalized == entry.path,
            "entry path {:?} is not normalized",
            entry.path
        );
        ensure!(
            seen.insert(entry.path.as_str()),
            "duplicate entry path {:?}",
            entry.path
        );
        match &entry.kind {
            EntryKind::Dir => {}
            EntryKind::File { offset, size, .. } => {
                let end = offset
                    .checked_add(*size)
                    .ok_or_else(|| anyhow::anyhow!("file {:?} offset overflow", entry.path))?;
                ensure!(
                    end <= manifest.payload_size,
                    "file {:?} slice {offset}..{end} exceeds payload size {}",
                    entry.path,
                    manifest.payload_size
                );
            }
            EntryKind::Symlink { target } => {
                validate_symlink_target(&entry.path, target)?;
            }
        }
    }

    // Resolve config and optional php.ini through Vfs so pack-time validation uses the exact
    // same symlink and directory traversal rules as runtime lookup.
    let vfs = Vfs::from_manifest_only(manifest);
    for (label, rel) in [
        ("config", Some(manifest.config.as_str())),
        ("php.ini", manifest.php_ini.as_deref()),
    ] {
        let Some(rel) = rel else { continue };
        let full = format!("{VIRTUAL_ROOT}/{rel}");
        match vfs.lookup(&full, None, true) {
            VfsLookup::Found {
                node: VfsNode::File { .. },
                ..
            } => {}
            VfsLookup::Found {
                node: VfsNode::Dir { .. },
                ..
            } => bail!("bundle {label} path {rel:?} is a directory"),
            VfsLookup::Loop => bail!("bundle {label} path {rel:?} exceeded symlink depth limit"),
            _ => bail!("bundle is missing {label} file {rel:?}"),
        }
    }
    Ok(())
}

fn take_bytes<'a, const N: usize>(
    input: &'a [u8],
    err: &str,
) -> anyhow::Result<([u8; N], &'a [u8])> {
    let (head, tail) = input
        .split_at_checked(N)
        .ok_or_else(|| anyhow::anyhow!("{err}"))?;
    let bytes: [u8; N] = head.try_into().map_err(|_| anyhow::anyhow!("{err}"))?;
    Ok((bytes, tail))
}

fn take_u32_le<'a>(input: &'a [u8], err: &str) -> anyhow::Result<(u32, &'a [u8])> {
    let (bytes, tail) = take_bytes::<4>(input, err)?;
    Ok((u32::from_le_bytes(bytes), tail))
}

fn take_u64_le<'a>(input: &'a [u8], err: &str) -> anyhow::Result<(u64, &'a [u8])> {
    let (bytes, tail) = take_bytes::<8>(input, err)?;
    Ok((u64::from_le_bytes(bytes), tail))
}

struct RawEntry {
    rel: String,
    kind: RawKind,
    mode: u32,
    mtime: u64,
}

enum RawKind {
    File(PathBuf),
    Dir,
    Symlink(String),
}

fn collect_dir(
    root: &Path,
    prefix: &str,
    skip_output: Option<&Path>,
    out: &mut Vec<RawEntry>,
) -> anyhow::Result<()> {
    let dir_path = if prefix.is_empty() {
        root.to_path_buf()
    } else {
        root.join(prefix)
    };
    let mut children: Vec<_> = fs::read_dir(&dir_path)
        .with_context(|| format!("reading directory {}", dir_path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("iterating directory {}", dir_path.display()))?;
    children.sort_by_key(|e| e.file_name());

    for entry in children {
        let fs_path = entry.path();
        if let Some(skip) = skip_output
            && std::path::absolute(&fs_path).ok().as_deref() == Some(skip)
        {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_str().ok_or_else(|| {
            anyhow::anyhow!(
                "non-UTF-8 path in application directory: {}",
                fs_path.display()
            )
        })?;
        let rel = if prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{prefix}/{name_str}")
        };

        let meta = fs::symlink_metadata(&fs_path)
            .with_context(|| format!("stat {}", fs_path.display()))?;
        let ft = meta.file_type();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs().max(1))
            .unwrap_or(1);

        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o777
        };
        #[cfg(not(unix))]
        let mode = if ft.is_dir() { 0o755 } else { 0o644 };

        if ft.is_symlink() {
            let link_target = fs::read_link(&fs_path)
                .with_context(|| format!("reading symlink {}", fs_path.display()))?;
            let target_str = link_target.to_str().ok_or_else(|| {
                anyhow::anyhow!("non-UTF-8 symlink target at {}", fs_path.display())
            })?;
            ensure!(
                !matches!(link_target.components().next(), Some(Component::RootDir)),
                "symlink {} has absolute target {}",
                fs_path.display(),
                link_target.display()
            );
            out.push(RawEntry {
                rel,
                kind: RawKind::Symlink(target_str.to_string()),
                mode,
                mtime,
            });
        } else if ft.is_dir() {
            out.push(RawEntry {
                rel: rel.clone(),
                kind: RawKind::Dir,
                mode,
                mtime,
            });
            collect_dir(root, &rel, skip_output, out)?;
        } else if ft.is_file() {
            out.push(RawEntry {
                rel,
                kind: RawKind::File(fs_path),
                mode,
                mtime,
            });
        } else {
            bail!("unsupported special file in bundle: {}", fs_path.display());
        }
    }
    Ok(())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}
