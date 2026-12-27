use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::temp;

pub(crate) const MAGIC: &[u8; 16] = b"RAPIRA_BUNDLE\0\0\0";
const FORMAT_VERSION: u32 = 1;
pub(crate) const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
const MAX_SYMLINK_DEPTH: usize = 40;
/// Upper bound on uncompressed bundle payload size (1 GiB).
pub(crate) const MAX_PAYLOAD_BYTES: u64 = 1024 * 1024 * 1024;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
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
    File { offset: u64, size: u64 },
    Dir,
    Symlink { target: String },
}

/// Decoded and SHA-256 verified application bundle backed by one contiguous payload buffer.
#[derive(Debug, Clone)]
pub struct Bundle {
    pub manifest: Manifest,
    pub manifest_sha256: String,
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
#[optimize(size)]
pub fn pack_dir(root_dir: &Path, opts: PackOptions) -> anyhow::Result<Vec<u8>> {
    let root_canon = fs::canonicalize(root_dir)
        .with_context(|| format!("resolving application directory {}", root_dir.display()))?;
    ensure!(
        root_canon.is_dir(),
        "{} is not a directory",
        root_dir.display()
    );

    validate_relative_path(&opts.config)
        .with_context(|| format!("invalid config path {:?}", opts.config))?;
    if let Some(path) = &opts.php_ini {
        validate_relative_path(path).with_context(|| format!("invalid php.ini path {path:?}"))?;
    }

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

    let expected = raw_entries
        .iter()
        .try_fold(0, |total, raw| match raw.kind {
            RawKind::File { size, .. } => check_payload_limit(total, size, MAX_PAYLOAD_BYTES),
            _ => Ok(total),
        })?;
    // Keep room for one byte past the expected end, even at the payload limit.
    let mut payload = Vec::new();
    payload
        .try_reserve_exact(expected as usize + 1)
        .context("reserving space for the bundle payload")?;
    let mut scanned = 0;
    let mut growth = 8192;
    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw in raw_entries {
        let kind = match raw.kind {
            RawKind::Dir => EntryKind::Dir,
            RawKind::Symlink(target) => {
                validate_symlink_target(&raw.rel, &target)?;
                EntryKind::Symlink { target }
            }
            RawKind::File { path, size } => {
                let offset = payload.len() as u64;
                append_file(&path, &mut payload, &mut growth)
                    .with_context(|| format!("reading file {}", path.display()))?;
                // Include space that this file used from the reserve for later files.
                scanned += size as usize;
                growth = growth.max(payload.len().saturating_sub(scanned));
                let size = payload.len() as u64 - offset;
                EntryKind::File { offset, size }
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
        config: opts.config,
        php_ini: opts.php_ini,
        created_at,
        payload_sha256: sha256_hex(&payload),
        payload_size: payload.len() as u64,
        entries,
    };

    encode(&manifest, &payload, opts.compression_level)
}

fn append_file(path: &Path, payload: &mut Vec<u8>, growth: &mut usize) -> anyhow::Result<()> {
    let file = fs::File::open(path)?;
    loop {
        let spare = payload.capacity() - payload.len();
        if (&file).take(spare as u64).read_to_end(payload)? < spare {
            return Ok(());
        }
        check_payload_limit(payload.len() as u64, 0, MAX_PAYLOAD_BYTES)?;
        let remaining = MAX_PAYLOAD_BYTES as usize + 1 - payload.len();
        payload.try_reserve_exact(remaining.min(*growth))?;
        *growth *= 2;
    }
}

#[optimize(size)]
fn encode(manifest: &Manifest, payload: &[u8], compression_level: i32) -> anyhow::Result<Vec<u8>> {
    validate_manifest(manifest)?;
    ensure!(
        payload.len() as u64 == manifest.payload_size,
        "payload length {} does not match manifest payload_size {}",
        payload.len(),
        manifest.payload_size
    );

    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    // Write each length after the encoder finishes its section.
    let manifest_at = out.len();
    out.extend_from_slice(&0u32.to_le_bytes());
    let start = out.len();
    serde_json::to_writer(&mut out, manifest).context("serializing bundle manifest")?;
    let manifest_len = out.len() - start;
    ensure!(
        manifest_len <= MAX_MANIFEST_BYTES,
        "bundle manifest exceeds {MAX_MANIFEST_BYTES} bytes"
    );
    out[manifest_at..start].copy_from_slice(&(manifest_len as u32).to_le_bytes());

    let payload_at = out.len();
    out.extend_from_slice(&0u64.to_le_bytes());
    let start = out.len();
    zstd::stream::copy_encode(payload, &mut out, compression_level)
        .context("compressing bundle payload")?;
    let compressed_len = (out.len() - start) as u64;
    out[payload_at..start].copy_from_slice(&compressed_len.to_le_bytes());
    Ok(out)
}

fn check_payload_limit(current: u64, add: u64, limit: u64) -> anyhow::Result<u64> {
    current
        .checked_add(add)
        .filter(|&total| total <= limit)
        .ok_or_else(|| anyhow::anyhow!("bundle payload exceeds {limit} bytes"))
}

struct ParsedHeader<'a> {
    manifest: Manifest,
    manifest_sha256: String,
    compressed: &'a [u8],
}

/// Parses and validates a bundle header and manifest without decompressing the payload.
fn parse_header(data: &[u8]) -> anyhow::Result<ParsedHeader<'_>> {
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
    Ok(ParsedHeader {
        manifest,
        manifest_sha256: sha256_hex(manifest_bytes),
        compressed,
    })
}

/// Decompresses and SHA-256 verifies a bundle payload whose manifest was already validated.
fn decode_payload(
    manifest: Manifest,
    manifest_sha256: String,
    compressed: &[u8],
) -> anyhow::Result<Bundle> {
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
        manifest_sha256,
        payload: Bytes::from(payload),
    })
}

/// Decodes and verifies a binary bundle, returning its manifest and uncompressed payload.
pub fn decode(data: &[u8]) -> anyhow::Result<Bundle> {
    let header = parse_header(data)?;
    decode_payload(header.manifest, header.manifest_sha256, header.compressed)
}

/// Extracts an encoded bundle into `<dest>/<hash16>`.
/// Reuses an existing extraction when the manifest header validates and the config file exists.
/// On a miss, decodes the payload into a staging directory and publishes it with `rename`.
pub fn extract_to_dir(data: &[u8], dest: &Path) -> anyhow::Result<ExtractedBundle> {
    let header = parse_header(data)?;
    fs::create_dir_all(dest)
        .with_context(|| format!("creating extract directory {}", dest.display()))?;

    let target_root = dest.join(&header.manifest_sha256[..16]);
    let make_extracted = |root: PathBuf, m: &Manifest| ExtractedBundle {
        config: root.join(&m.config),
        php_ini: m.php_ini.as_ref().map(|p| root.join(p)),
        root,
    };

    if target_root.join(&header.manifest.config).is_file() {
        return Ok(make_extracted(target_root, &header.manifest));
    }

    let bundle = decode_payload(header.manifest, header.manifest_sha256, header.compressed)?;

    let ((), mut guard) = temp::create_unique(dest, ".tmp-", "", true, |candidate| {
        DirBuilder::new().mode(0o700).create(candidate)
    })
    .map_err(|(candidate, e)| {
        anyhow::Error::new(e).context(format!(
            "creating staging directory {}",
            candidate.display()
        ))
    })?;
    let stage_dir = guard.path().to_path_buf();

    for entry in &bundle.manifest.entries {
        if matches!(entry.kind, EntryKind::Dir) {
            fs::create_dir_all(stage_dir.join(&entry.path))
                .with_context(|| format!("creating directory {:?}", entry.path))?;
        }
    }

    for entry in &bundle.manifest.entries {
        let target = stage_dir.join(&entry.path);
        if !matches!(entry.kind, EntryKind::Dir)
            && let Some(parent) = target.parent()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating parent directory for {:?}", entry.path))?;
        }
        match &entry.kind {
            EntryKind::Dir => {}
            EntryKind::File { offset, size } => {
                let start = *offset as usize;
                let end = start + *size as usize;
                let slice = bundle.payload.get(start..end).ok_or_else(|| {
                    anyhow::anyhow!("file {:?} exceeds bundle payload", entry.path)
                })?;
                let mode = entry.mode & 0o777;
                // create_new catches case-insensitive collisions in a fresh staging tree.
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .open(&target)
                    .with_context(|| format!("creating file {:?}", entry.path))?;
                file.write_all(slice)
                    .with_context(|| format!("writing file {:?}", entry.path))?;
                file.set_permissions(fs::Permissions::from_mode(mode))
                    .with_context(|| format!("setting permissions on {:?}", entry.path))?;
                if entry.mtime > 0
                    && let Some(mtime) = UNIX_EPOCH.checked_add(Duration::from_secs(entry.mtime))
                {
                    let _ = file.set_modified(mtime);
                }
            }
            EntryKind::Symlink {
                target: link_target,
            } => {
                std::os::unix::fs::symlink(link_target, &target).with_context(|| {
                    format!("creating symlink {:?} -> {link_target}", entry.path)
                })?;
            }
        }
    }

    // Apply directory mtimes and permissions deepest-first so read-only parents do not block children.
    let mut dirs: Vec<&Entry> = bundle
        .manifest
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::Dir))
        .collect();
    dirs.sort_by_key(|entry| std::cmp::Reverse(entry.path.len()));
    for entry in dirs {
        let dir_path = stage_dir.join(&entry.path);
        if entry.mtime > 0
            && let Some(mtime) = UNIX_EPOCH.checked_add(Duration::from_secs(entry.mtime))
            && let Ok(dir_file) = fs::File::open(&dir_path)
        {
            let _ = dir_file.set_modified(mtime);
        }
        let mode = entry.mode & 0o777;
        fs::set_permissions(&dir_path, fs::Permissions::from_mode(mode))
            .with_context(|| format!("setting permissions on directory {:?}", entry.path))?;
    }

    match fs::rename(&stage_dir, &target_root) {
        Ok(()) => {
            guard.disarm();
            Ok(make_extracted(target_root, &bundle.manifest))
        }
        // Another process published the same immutable bundle hash first.
        Err(_) if target_root.join(&bundle.manifest.config).is_file() => {
            Ok(make_extracted(target_root, &bundle.manifest))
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

fn check_portable_relative(raw: &str, label: &str) -> anyhow::Result<()> {
    ensure!(!raw.is_empty(), "{label} must not be empty");
    ensure!(!raw.contains('\0'), "{label} must not contain NUL");
    ensure!(!raw.contains('\\'), "{label} must not contain backslashes");
    ensure!(!raw.starts_with('/'), "{label} must be relative: {raw:?}");
    Ok(())
}

/// Checks each component of a relative bundle path.
pub fn validate_relative_path(raw: &str) -> anyhow::Result<&str> {
    check_portable_relative(raw, "path")?;
    for segment in raw.split('/') {
        ensure!(
            !segment.is_empty() && segment != "." && segment != "..",
            "path contains invalid segment: {raw:?}"
        );
    }
    Ok(raw)
}

fn validate_symlink_target(link_rel_path: &str, target: &str) -> anyhow::Result<()> {
    check_portable_relative(target, &format!("symlink {link_rel_path:?} target"))?;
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

fn validate_manifest(manifest: &Manifest) -> anyhow::Result<()> {
    ensure!(
        manifest.payload_size <= MAX_PAYLOAD_BYTES,
        "bundle payload size {} exceeds limit {MAX_PAYLOAD_BYTES}",
        manifest.payload_size
    );
    validate_relative_path(&manifest.config)?;
    if let Some(ini) = &manifest.php_ini {
        validate_relative_path(ini)?;
    }

    let mut by_path: HashMap<&str, &EntryKind> = HashMap::with_capacity(manifest.entries.len());
    let mut implicit_dirs: HashSet<&str> = HashSet::new();
    for entry in &manifest.entries {
        validate_relative_path(&entry.path)?;
        ensure!(
            by_path.insert(entry.path.as_str(), &entry.kind).is_none(),
            "duplicate entry path {:?}",
            entry.path
        );
        let mut cur = entry.path.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            implicit_dirs.insert(parent);
            cur = parent;
        }
        match &entry.kind {
            EntryKind::Dir => {}
            EntryKind::File { offset, size } => {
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

    for &dir in &implicit_dirs {
        ensure!(
            !matches!(
                by_path.get(dir),
                Some(EntryKind::File { .. } | EntryKind::Symlink { .. })
            ),
            "path {dir:?} is both a parent directory and a non-directory entry"
        );
    }

    for entry in &manifest.entries {
        if matches!(entry.kind, EntryKind::Symlink { .. }) {
            resolve_manifest_path(&by_path, &implicit_dirs, "symlink", &entry.path, false)?;
        }
    }

    resolve_manifest_path(&by_path, &implicit_dirs, "config", &manifest.config, true)?;
    if let Some(ini) = &manifest.php_ini {
        resolve_manifest_path(&by_path, &implicit_dirs, "php.ini", ini, true)?;
    }
    Ok(())
}

/// Resolves `rel` through relative symlinks inside the manifest.
/// When `require_file` is true, confirms the final entry is a regular file.
fn resolve_manifest_path(
    by_path: &HashMap<&str, &EntryKind>,
    implicit_dirs: &HashSet<&str>,
    label: &str,
    rel: &str,
    require_file: bool,
) -> anyhow::Result<()> {
    let mut pending: VecDeque<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    let mut stack: Vec<&str> = Vec::new();
    let mut hops = 0usize;
    let mut must_be_dir = false;

    while let Some(seg) = pending.pop_front() {
        match seg {
            "." => continue,
            ".." => {
                ensure!(
                    stack.pop().is_some(),
                    "bundle {label} path {rel:?} escapes bundle root"
                );
                continue;
            }
            _ => stack.push(seg),
        }
        let cur = stack.join("/");
        let is_last = pending.is_empty();
        match by_path.get(cur.as_str()) {
            Some(EntryKind::Symlink { target }) => {
                hops += 1;
                ensure!(
                    hops <= MAX_SYMLINK_DEPTH,
                    "bundle {label} path {rel:?} exceeded symlink depth limit"
                );
                if is_last && target.ends_with('/') {
                    must_be_dir = true;
                }
                stack.pop();
                for part in target.rsplit('/').filter(|s| !s.is_empty()) {
                    pending.push_front(part);
                }
            }
            Some(EntryKind::File { .. }) => {
                if require_file {
                    ensure!(
                        is_last && !must_be_dir,
                        "bundle is missing {label} file {rel:?}"
                    );
                }
                return Ok(());
            }
            Some(EntryKind::Dir) => {
                if is_last && require_file {
                    bail!("bundle {label} path {rel:?} is a directory");
                }
            }
            None if implicit_dirs.contains(cur.as_str()) => {
                if is_last && require_file {
                    bail!("bundle {label} path {rel:?} is a directory");
                }
            }
            None if require_file => bail!("bundle is missing {label} file {rel:?}"),
            None => {}
        }
    }
    if require_file {
        bail!("bundle {label} path {rel:?} is a directory");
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
    File { path: PathBuf, size: u64 },
    Dir,
    Symlink(String),
}

#[optimize(size)]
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
        let mode = meta.permissions().mode() & 0o777;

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
                kind: RawKind::File {
                    path: fs_path,
                    size: meta.len(),
                },
                mode,
                mtime,
            });
        } else {
            bail!("unsupported special file in bundle: {}", fs_path.display());
        }
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_manifest(
        config: &str,
        php_ini: Option<&str>,
        files: &[&str],
        dirs: &[&str],
        symlinks: &[(&str, &str)],
    ) -> Manifest {
        let mut entries = Vec::new();
        for &d in dirs {
            entries.push(Entry {
                path: d.to_string(),
                kind: EntryKind::Dir,
                mode: 0o755,
                mtime: 1,
            });
        }
        for &f in files {
            entries.push(Entry {
                path: f.to_string(),
                kind: EntryKind::File { offset: 0, size: 0 },
                mode: 0o644,
                mtime: 1,
            });
        }
        for &(path, target) in symlinks {
            entries.push(Entry {
                path: path.to_string(),
                kind: EntryKind::Symlink {
                    target: target.to_string(),
                },
                mode: 0o777,
                mtime: 1,
            });
        }
        Manifest {
            config: config.to_string(),
            php_ini: php_ini.map(str::to_string),
            created_at: 1,
            payload_sha256: sha256_hex(b""),
            payload_size: 0,
            entries,
        }
    }

    #[test]
    fn validate_relative_path_cases() {
        struct Case {
            name: &'static str,
            input: &'static str,
            want: Result<&'static str, &'static str>,
        }
        let cases = [
            Case {
                name: "simple file",
                input: "rapira.toml",
                want: Ok("rapira.toml"),
            },
            Case {
                name: "nested file",
                input: "vendor/autoload.php",
                want: Ok("vendor/autoload.php"),
            },
            Case {
                name: "empty rejected",
                input: "",
                want: Err("empty"),
            },
            Case {
                name: "leading slash rejected",
                input: "/app/worker.php",
                want: Err("relative"),
            },
            Case {
                name: "parent traversal rejected",
                input: "a/../b.php",
                want: Err("invalid segment"),
            },
            Case {
                name: "dot segment rejected",
                input: "./worker.php",
                want: Err("invalid segment"),
            },
            Case {
                name: "double slash rejected",
                input: "a//b.php",
                want: Err("invalid segment"),
            },
            Case {
                name: "backslash rejected",
                input: "a\\b.php",
                want: Err("backslashes"),
            },
            Case {
                name: "nul rejected",
                input: "a\0b.php",
                want: Err("NUL"),
            },
        ];
        for case in cases {
            let got = validate_relative_path(case.input);
            match (got, case.want) {
                (Ok(actual), Ok(expected)) => assert_eq!(actual, expected, "{}", case.name),
                (Err(err), Err(needle)) => assert!(
                    err.to_string().contains(needle),
                    "{}: expected {needle:?}, got {err}",
                    case.name
                ),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn validate_symlink_target_cases() {
        struct Case {
            name: &'static str,
            link: &'static str,
            target: &'static str,
            want_err: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "sibling relative link",
                link: "public/current.txt",
                target: "hello.txt",
                want_err: None,
            },
            Case {
                name: "parent relative link within root",
                link: "public/assets/logo.txt",
                target: "../hello.txt",
                want_err: None,
            },
            Case {
                name: "absolute link rejected",
                link: "public/bad",
                target: "/etc/passwd",
                want_err: Some("must be relative"),
            },
            Case {
                name: "escaping relative link rejected",
                link: "public/escape",
                target: "../../etc/passwd",
                want_err: Some("escapes bundle root"),
            },
            Case {
                name: "root escape from top level rejected",
                link: "escape",
                target: "../secret",
                want_err: Some("escapes bundle root"),
            },
        ];
        for case in cases {
            let got = validate_symlink_target(case.link, case.target);
            match (got, case.want_err) {
                (Ok(()), None) => {}
                (Err(err), Some(needle)) => assert!(
                    err.to_string().contains(needle),
                    "{}: expected {needle:?}, got {err}",
                    case.name
                ),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn validate_manifest_cases() {
        struct Case {
            name: &'static str,
            manifest: Manifest,
            want_err: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "config and php.ini through directory symlink",
                manifest: mem_manifest(
                    "current/rapira.toml",
                    Some("current/php.ini"),
                    &["release/rapira.toml", "release/php.ini"],
                    &["release"],
                    &[("current", "release")],
                ),
                want_err: None,
            },
            Case {
                name: "config symlink with trailing slash rejected",
                manifest: mem_manifest(
                    "settings",
                    None,
                    &["release/rapira.toml"],
                    &["release"],
                    &[("settings", "release/rapira.toml/")],
                ),
                want_err: Some("missing config file"),
            },
            Case {
                name: "symlink cycle on config rejected",
                manifest: mem_manifest("a", None, &[], &[], &[("a", "b"), ("b", "a")]),
                want_err: Some("symlink depth limit"),
            },
            Case {
                name: "chained symlink escaping root rejected",
                manifest: mem_manifest(
                    "rapira.toml",
                    None,
                    &["rapira.toml"],
                    &["a"],
                    &[("a/b", ".."), ("a/escape", "b/../secret")],
                ),
                want_err: Some("escapes bundle root"),
            },
            Case {
                name: "symlink colliding with parent directory rejected",
                manifest: mem_manifest(
                    "rapira.toml",
                    None,
                    &["rapira.toml", "link/child.txt"],
                    &[],
                    &[("link", "other")],
                ),
                want_err: Some("both a parent directory and a non-directory"),
            },
            Case {
                name: "oversized declared payload_size rejected",
                manifest: Manifest {
                    config: "rapira.toml".to_string(),
                    php_ini: None,
                    created_at: 1,
                    payload_sha256: "0".repeat(64),
                    payload_size: MAX_PAYLOAD_BYTES + 1,
                    entries: vec![Entry {
                        path: "rapira.toml".to_string(),
                        kind: EntryKind::File { offset: 0, size: 0 },
                        mode: 0o644,
                        mtime: 1,
                    }],
                },
                want_err: Some("exceeds limit"),
            },
        ];
        for case in cases {
            let got = validate_manifest(&case.manifest);
            match (got, case.want_err) {
                (Ok(()), None) => {}
                (Err(err), Some(needle)) => assert!(
                    err.to_string().contains(needle),
                    "{}: expected {needle:?}, got {err}",
                    case.name
                ),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn decode_cases() {
        let small_payload = b"[http]\n";
        let manifest = Manifest {
            config: "rapira.toml".to_string(),
            php_ini: None,
            created_at: 1,
            payload_sha256: sha256_hex(small_payload),
            payload_size: small_payload.len() as u64,
            entries: vec![Entry {
                path: "rapira.toml".to_string(),
                kind: EntryKind::File {
                    offset: 0,
                    size: small_payload.len() as u64,
                },
                mode: 0o644,
                mtime: 1,
            }],
        };

        let valid = encode(&manifest, small_payload, 3).unwrap();
        let mut tampered = valid.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;

        // Decompression stops when the compressed stream expands past manifest.payload_size.
        let big_payload = vec![b'A'; 256 * 1024];
        let big_compressed = zstd::stream::encode_all(&big_payload[..], 3).unwrap();
        let manifest_json = serde_json::to_vec(&manifest).unwrap();
        let mut bomb = Vec::new();
        bomb.extend_from_slice(MAGIC);
        bomb.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        bomb.extend_from_slice(&0u32.to_le_bytes());
        bomb.extend_from_slice(&(manifest_json.len() as u32).to_le_bytes());
        bomb.extend_from_slice(&manifest_json);
        bomb.extend_from_slice(&(big_compressed.len() as u64).to_le_bytes());
        bomb.extend_from_slice(&big_compressed);

        struct Case {
            name: &'static str,
            raw: Vec<u8>,
            want_err: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "valid encoded bundle round-trips",
                raw: valid,
                want_err: None,
            },
            Case {
                name: "tampered compressed payload fails integrity check",
                raw: tampered,
                want_err: Some("bundle payload SHA-256 mismatch"),
            },
            Case {
                name: "zstd stream exceeding declared payload_size is rejected",
                raw: bomb,
                want_err: Some("decompressed payload size"),
            },
        ];
        for case in cases {
            match (decode(&case.raw), case.want_err) {
                (Ok(decoded), None) => {
                    assert_eq!(decoded.payload.as_ref(), small_payload, "{}", case.name);
                }
                (Err(err), Some(needle)) => assert!(
                    err.to_string().contains(needle),
                    "{}: expected {needle:?}, got {err}",
                    case.name
                ),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn parse_header_validates_manifest_without_decompressing_payload() {
        let small_payload = b"[http]\n";
        let manifest = Manifest {
            config: "rapira.toml".to_string(),
            php_ini: None,
            created_at: 1,
            payload_sha256: sha256_hex(small_payload),
            payload_size: small_payload.len() as u64,
            entries: vec![Entry {
                path: "rapira.toml".to_string(),
                kind: EntryKind::File {
                    offset: 0,
                    size: small_payload.len() as u64,
                },
                mode: 0o644,
                mtime: 1,
            }],
        };

        let valid = encode(&manifest, small_payload, 3).unwrap();
        let mut tampered = valid.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        let truncated = valid[..valid.len() - 1].to_vec();

        struct Case {
            name: &'static str,
            raw: Vec<u8>,
            want_err: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "valid bundle header parses cleanly",
                raw: valid,
                want_err: None,
            },
            Case {
                name: "tampered payload bytes still parse header for warm extract check",
                raw: tampered,
                want_err: None,
            },
            Case {
                name: "truncated payload length rejected by header parse",
                raw: truncated,
                want_err: Some("payload length mismatch"),
            },
        ];
        for case in cases {
            match (parse_header(&case.raw), case.want_err) {
                (Ok(parsed), None) => {
                    assert_eq!(parsed.manifest, manifest, "{}", case.name);
                    assert_eq!(
                        parsed.manifest_sha256,
                        sha256_hex(&serde_json::to_vec(&manifest).unwrap()),
                        "{}",
                        case.name
                    );
                }
                (Err(err), Some(needle)) => assert!(
                    err.to_string().contains(needle),
                    "{}: expected {needle:?}, got {err}",
                    case.name
                ),
                (Ok(_), Some(needle)) => {
                    panic!("{}: expected error {needle:?}, got Ok", case.name)
                }
                (Err(err), None) => panic!("{}: unexpected error: {err}", case.name),
            }
        }
    }

    #[test]
    fn check_payload_limit_enforces_cap() {
        assert_eq!(check_payload_limit(100, 24, 124).unwrap(), 124);
        assert!(check_payload_limit(100, 25, 124).is_err());
        assert!(check_payload_limit(u64::MAX, 1, u64::MAX).is_err());
    }
}
