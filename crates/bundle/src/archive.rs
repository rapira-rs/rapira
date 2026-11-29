use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::VIRTUAL_ROOT;

pub const MAGIC: &[u8; 16] = b"RAPIRA_BUNDLE\0\0\0";
pub const FORMAT_VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound on uncompressed bundle payload size (1 GiB).
pub const MAX_PAYLOAD_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_SYMLINK_DEPTH: usize = 40;
const MARKER_FILE: &str = ".rapira-bundle.sha256";
const OWNED_FILE: &str = ".rapira-bundle.owned";
const LOCK_FILE: &str = ".rapira-bundle.lock";
const RESERVED_PREFIX: &str = ".rapira-bundle.";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
        match raw.kind {
            RawKind::Dir => {
                entries.push(Entry {
                    path: raw.rel,
                    kind: EntryKind::Dir,
                    mode: raw.mode,
                    mtime: raw.mtime,
                });
            }
            RawKind::Symlink(target) => {
                validate_symlink_target(&raw.rel, &target)?;
                entries.push(Entry {
                    path: raw.rel,
                    kind: EntryKind::Symlink { target },
                    mode: raw.mode,
                    mtime: raw.mtime,
                });
            }
            RawKind::File(fs_path) => {
                let bytes = fs::read(&fs_path)
                    .with_context(|| format!("reading file {}", fs_path.display()))?;
                let offset = payload.len() as u64;
                let size = bytes.len() as u64;
                let sha256 = sha256_hex(&bytes);
                payload.extend_from_slice(&bytes);
                entries.push(Entry {
                    path: raw.rel,
                    kind: EntryKind::File {
                        offset,
                        size,
                        sha256,
                    },
                    mode: raw.mode,
                    mtime: raw.mtime,
                });
            }
        }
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

    validate_manifest(&manifest)?;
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

    let mut out =
        Vec::with_capacity(MAGIC.len() + 4 + 4 + 4 + manifest_json.len() + 8 + compressed.len());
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
    let header_len = MAGIC.len() + 12;
    ensure!(data.len() >= header_len, "bundle is truncated");
    ensure!(&data[..MAGIC.len()] == MAGIC, "invalid bundle magic");

    let mut pos = MAGIC.len();
    let version = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
    pos += 4;
    ensure!(
        version == FORMAT_VERSION,
        "unsupported bundle format version {version} (expected {FORMAT_VERSION})"
    );
    let flags = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
    pos += 4;
    ensure!(flags == 0, "unsupported bundle flags {flags:#x}");

    let manifest_len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;
    ensure!(
        manifest_len <= MAX_MANIFEST_BYTES,
        "bundle manifest length {manifest_len} exceeds limit"
    );
    ensure!(
        data.len().saturating_sub(pos) >= manifest_len + 8,
        "bundle manifest is truncated"
    );

    let manifest: Manifest = serde_json::from_slice(&data[pos..pos + manifest_len])
        .context("parsing bundle manifest")?;
    pos += manifest_len;

    let payload_len = usize::try_from(u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap()))
        .context("bundle payload length overflow")?;
    pos += 8;
    ensure!(
        data.len().saturating_sub(pos) == payload_len,
        "bundle payload length mismatch"
    );

    validate_manifest(&manifest)?;

    let limit = manifest.payload_size.min(MAX_PAYLOAD_BYTES);
    let decoder = zstd::stream::read::Decoder::new(&data[pos..pos + payload_len])
        .context("initializing bundle zstd decoder")?;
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

#[derive(Debug, Serialize, Deserialize)]
struct ExtractMarker {
    hash: String,
    entries: Vec<MarkedEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MarkedEntry {
    path: String,
    is_dir: bool,
}

fn find_case_collision(entries: &[Entry]) -> Option<(&str, &str)> {
    let mut seen: HashMap<String, &str> = HashMap::with_capacity(entries.len());
    for entry in entries {
        let folded = entry.path.to_lowercase();
        if let Some(&prev) = seen.get(&folded) {
            return Some((prev, entry.path.as_str()));
        }
        seen.insert(folded, entry.path.as_str());
    }
    None
}

/// Extracts a verified bundle into `dest` and returns the path to its config file.
/// Concurrent extractors on the same destination serialize via a lock file; re-runs with the
/// same bundle identity skip redundant writes, and upgrades retire stale bundled entries.
pub fn extract_to_dir(bundle: &Bundle, dest: &Path) -> anyhow::Result<PathBuf> {
    validate_manifest(&bundle.manifest)?;
    fs::create_dir_all(dest)
        .with_context(|| format!("creating extract directory {}", dest.display()))?;

    let marker_value = bundle_identity_hash(&bundle.manifest)?;
    #[cfg(unix)]
    {
        extract_to_dir_unix(bundle, dest, &marker_value)?;
    }
    #[cfg(not(unix))]
    {
        extract_to_dir_fallback(bundle, dest, &marker_value)?;
    }

    Ok(dest.join(&bundle.manifest.config))
}

#[cfg(unix)]
fn extract_to_dir_unix(bundle: &Bundle, dest: &Path, marker_value: &str) -> anyhow::Result<()> {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;

    fn open_dir_nofollow(parent: RawFd, name: &CStr) -> io::Result<OwnedFd> {
        // SAFETY: `parent` is a valid directory fd and `name` is a NUL-terminated path segment.
        let fd = unsafe {
            libc::openat(
                parent,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: `fd` is a newly opened descriptor owned by this function.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    }

    fn ensure_dir_at(root: &OwnedFd, rel: &str) -> anyhow::Result<OwnedFd> {
        let mut cur = root.try_clone().context("duplicating extract root fd")?;
        if rel.is_empty() {
            return Ok(cur);
        }
        for seg in rel.split('/') {
            let c_seg = CString::new(seg).context("invalid path segment")?;
            // SAFETY: `cur` is a valid directory fd and `c_seg` is a NUL-terminated single segment.
            let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), c_seg.as_ptr(), 0o755) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err).with_context(|| {
                        format!("creating directory component {seg:?} in {rel:?}")
                    });
                }
            }
            cur = open_dir_nofollow(cur.as_raw_fd(), &c_seg).with_context(|| {
                format!("opening directory component {seg:?} in {rel:?} without following symlinks")
            })?;
        }
        Ok(cur)
    }

    fn open_existing_dir_at(root: &OwnedFd, rel: &str) -> io::Result<OwnedFd> {
        let mut cur = root.try_clone()?;
        if rel.is_empty() {
            return Ok(cur);
        }
        for seg in rel.split('/') {
            let c_seg = CString::new(seg)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in segment"))?;
            cur = open_dir_nofollow(cur.as_raw_fd(), &c_seg)?;
        }
        Ok(cur)
    }

    fn split_parent_name(rel: &str) -> (&str, &str) {
        match rel.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", rel),
        }
    }

    fn unlink_or_rmdir(dir_fd: RawFd, name: &CStr) -> io::Result<()> {
        // SAFETY: `dir_fd` is a valid directory fd and `name` is a single segment.
        let rc = unsafe { libc::unlinkat(dir_fd, name.as_ptr(), 0) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(());
        }
        // On Linux unlinking a directory returns EISDIR; on macOS it returns EPERM.
        if matches!(err.raw_os_error(), Some(libc::EISDIR | libc::EPERM)) {
            // SAFETY: `dir_fd` is a valid directory fd and `name` is a single segment.
            let rc2 = unsafe { libc::unlinkat(dir_fd, name.as_ptr(), libc::AT_REMOVEDIR) };
            if rc2 == 0 {
                return Ok(());
            }
            let err2 = io::Error::last_os_error();
            if err2.kind() == io::ErrorKind::NotFound
                || matches!(err2.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST))
            {
                return Ok(());
            }
            return Err(err2);
        }
        Err(err)
    }

    fn read_json_at<T: serde::de::DeserializeOwned>(
        root: &OwnedFd,
        filename: &str,
        label: &str,
    ) -> anyhow::Result<Option<T>> {
        let c_name = CString::new(filename).context("invalid metadata filename")?;
        // O_NONBLOCK prevents blocking on a FIFO placed at the metadata path while the lock is held.
        // SAFETY: `root` is a valid directory fd and `c_name` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                root.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound
                || matches!(err.raw_os_error(), Some(libc::ELOOP))
            {
                return Ok(None);
            }
            return Err(err).with_context(|| format!("opening {label}"));
        }
        // SAFETY: `fd` is a newly opened descriptor owned here.
        let mut file = unsafe { fs::File::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `file` holds a live descriptor and `st` is writable.
        if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error()).with_context(|| format!("stating {label}"));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Ok(None);
        }
        let mut text = String::new();
        file.read_to_string(&mut text)
            .with_context(|| format!("reading {label}"))?;
        Ok(serde_json::from_str(&text).ok())
    }

    fn entry_exists_at(root: &OwnedFd, rel: &str) -> bool {
        let (parent, name) = split_parent_name(rel);
        let Ok(dir_fd) = open_existing_dir_at(root, parent) else {
            return false;
        };
        let Ok(c_name) = CString::new(name) else {
            return false;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir_fd` is a valid directory fd and `c_name` is NUL-terminated.
        unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            ) == 0
        }
    }

    struct UnlinkAtGuard<'a> {
        dir_fd: RawFd,
        name: &'a CStr,
        active: bool,
    }

    impl Drop for UnlinkAtGuard<'_> {
        fn drop(&mut self) {
            if self.active {
                // SAFETY: `dir_fd` outlives this guard and `name` is NUL-terminated.
                unsafe {
                    libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0);
                }
            }
        }
    }

    fn write_json_at<T: Serialize>(
        root: &OwnedFd,
        filename: &str,
        value: &T,
        label: &str,
    ) -> anyhow::Result<()> {
        let json = serde_json::to_vec(value).with_context(|| format!("serializing {label}"))?;
        let pid = std::process::id();
        let (mut file, c_tmp) = loop {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!("{filename}.tmp-{pid}-{seq}");
            let c_tmp = CString::new(tmp_name).context("temp metadata filename")?;
            // SAFETY: `root` is a valid directory fd and `c_tmp` is NUL-terminated.
            let fd = unsafe {
                libc::openat(
                    root.as_raw_fd(),
                    c_tmp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o644 as libc::c_uint,
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` is a newly created descriptor owned here.
                break (unsafe { fs::File::from_raw_fd(fd) }, c_tmp);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(err).with_context(|| format!("creating temporary {label}"));
        };

        let mut guard = UnlinkAtGuard {
            dir_fd: root.as_raw_fd(),
            name: &c_tmp,
            active: true,
        };
        file.write_all(&json)
            .with_context(|| format!("writing temporary {label}"))?;
        file.sync_all()
            .with_context(|| format!("syncing temporary {label}"))?;
        drop(file);

        let c_target = CString::new(filename).unwrap();
        // SAFETY: both names are NUL-terminated single segments inside `root`.
        let rc = unsafe {
            libc::renameat(
                root.as_raw_fd(),
                c_tmp.as_ptr(),
                root.as_raw_fd(),
                c_target.as_ptr(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()).with_context(|| format!("publishing {label}"));
        }
        guard.active = false;
        Ok(())
    }

    fn is_case_insensitive_dir(root: &OwnedFd) -> anyhow::Result<bool> {
        let pid = std::process::id();
        let (c_lower, c_upper) = loop {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let lower = format!("{RESERVED_PREFIX}case-{pid}-{seq}-a");
            let upper = format!("{RESERVED_PREFIX}case-{pid}-{seq}-A");
            let c_lower = CString::new(lower).unwrap();
            let c_upper = CString::new(upper).unwrap();
            // SAFETY: `root` is a valid directory fd and `c_lower` is NUL-terminated.
            let fd = unsafe {
                libc::openat(
                    root.as_raw_fd(),
                    c_lower.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` is owned here and immediately closed after creation.
                drop(unsafe { OwnedFd::from_raw_fd(fd) });
                break (c_lower, c_upper);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(err).context("probing extract directory case sensitivity");
        };
        let _guard = UnlinkAtGuard {
            dir_fd: root.as_raw_fd(),
            name: &c_lower,
            active: true,
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `root` is a valid directory fd and `c_upper` is NUL-terminated.
        let exists = unsafe {
            libc::fstatat(
                root.as_raw_fd(),
                c_upper.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            ) == 0
        };
        Ok(exists)
    }

    fn open_lock_file(root: &OwnedFd) -> io::Result<OwnedFd> {
        let c_lock = CString::new(LOCK_FILE).unwrap();
        // Use O_CREAT|O_EXCL then fallback to O_RDWR|O_NOFOLLOW so concurrent creators
        // do not hit the macOS APFS O_CREAT|O_NOFOLLOW race that returns ENOENT.
        for _ in 0..16 {
            // SAFETY: `root` is a valid directory fd and `c_lock` is NUL-terminated.
            let fd = unsafe {
                libc::openat(
                    root.as_raw_fd(),
                    c_lock.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` is a newly created descriptor owned here.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists && err.kind() != io::ErrorKind::NotFound {
                return Err(err);
            }
            // SAFETY: `root` is a valid directory fd and `c_lock` is NUL-terminated.
            let fd2 = unsafe {
                libc::openat(
                    root.as_raw_fd(),
                    c_lock.as_ptr(),
                    libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd2 >= 0 {
                // SAFETY: `fd2` is a newly opened descriptor owned here.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd2) });
            }
            let err2 = io::Error::last_os_error();
            if err2.kind() != io::ErrorKind::NotFound {
                return Err(err2);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "lock file could not be opened after retries",
        ))
    }

    let c_dest = CString::new(dest.as_os_str().as_bytes())
        .with_context(|| format!("extract directory {} contains NUL", dest.display()))?;
    // SAFETY: `c_dest` is a NUL-terminated filesystem path.
    let root_raw = unsafe {
        libc::open(
            c_dest.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_raw < 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("opening extract directory {}", dest.display()));
    }
    // SAFETY: `root_raw` is a newly opened directory descriptor.
    let root_fd = unsafe { OwnedFd::from_raw_fd(root_raw) };

    // Serialize concurrent extractors targeting the same directory.
    let _lock_fd = open_lock_file(&root_fd)
        .with_context(|| format!("opening extract lock in {}", dest.display()))?;
    loop {
        // SAFETY: `_lock_fd` is a valid open file descriptor.
        if unsafe { libc::flock(_lock_fd.as_raw_fd(), libc::LOCK_EX) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err)
                .with_context(|| format!("locking extract directory {}", dest.display()));
        }
    }

    let existing_marker: Option<ExtractMarker> =
        read_json_at(&root_fd, MARKER_FILE, "bundle marker")?;
    if let Some(ref existing) = existing_marker
        && existing.hash == marker_value
        && dest.join(&bundle.manifest.config).is_file()
    {
        return Ok(());
    }

    // Reject bundles whose entries collide on a case-insensitive destination before mutating files.
    if let Some((first, second)) = find_case_collision(&bundle.manifest.entries)
        && is_case_insensitive_dir(&root_fd)?
    {
        bail!(
            "bundle entries {first:?} and {second:?} collide on case-insensitive filesystem {}",
            dest.display()
        );
    }

    let new_entries: Vec<MarkedEntry> = bundle
        .manifest
        .entries
        .iter()
        .map(|e| MarkedEntry {
            path: e.path.clone(),
            is_dir: matches!(e.kind, EntryKind::Dir),
        })
        .collect();

    // Combine any persisted ownership journal with the previous marker before mutating files.
    // Only add newly planned entries that do not already exist on disk outside prior bundle
    // ownership, so a failed upgrade never claims untouched pre-existing operator files.
    let mut prev_owned: Vec<MarkedEntry> =
        read_json_at(&root_fd, OWNED_FILE, "ownership record")?.unwrap_or_default();
    if let Some(ref prev_marker) = existing_marker {
        let existing_paths: HashSet<String> = prev_owned.iter().map(|e| e.path.clone()).collect();
        for entry in &prev_marker.entries {
            if !existing_paths.contains(&entry.path) {
                prev_owned.push(entry.clone());
            }
        }
    }
    let mut combined_owned = prev_owned.clone();
    {
        let mut known: HashSet<String> = combined_owned.iter().map(|e| e.path.clone()).collect();
        for entry in &new_entries {
            if !known.contains(&entry.path) && !entry_exists_at(&root_fd, &entry.path) {
                known.insert(entry.path.clone());
                combined_owned.push(entry.clone());
            }
        }
    }
    write_json_at(&root_fd, OWNED_FILE, &combined_owned, "ownership record")?;

    // Invalidate any previous marker before mutating files so an interrupted extraction
    // never leaves a stale marker matching an older bundle.
    let c_marker = CString::new(MARKER_FILE).unwrap();
    // SAFETY: `root_fd` is a valid directory fd and `c_marker` is NUL-terminated.
    let rm_rc = unsafe { libc::unlinkat(root_fd.as_raw_fd(), c_marker.as_ptr(), 0) };
    if rm_rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::NotFound {
            return Err(err)
                .with_context(|| format!("invalidating bundle marker in {}", dest.display()));
        }
    }

    // Retire previously owned bundle entries that are absent or changed kind in the new bundle.
    if !prev_owned.is_empty() {
        let new_is_dir: HashMap<&str, bool> = bundle
            .manifest
            .entries
            .iter()
            .map(|e| (e.path.as_str(), matches!(e.kind, EntryKind::Dir)))
            .collect();
        prev_owned.sort_by(|a, b| {
            let da = a.path.bytes().filter(|&c| c == b'/').count();
            let db = b.path.bytes().filter(|&c| c == b'/').count();
            db.cmp(&da).then_with(|| b.path.cmp(&a.path))
        });
        for old in &prev_owned {
            if validate_relative_path(&old.path).is_err() || is_reserved_metadata_path(&old.path) {
                continue;
            }
            let retire = match new_is_dir.get(old.path.as_str()) {
                None => true,
                Some(&wants_dir) => wants_dir != old.is_dir,
            };
            if !retire {
                continue;
            }
            let (parent, name) = split_parent_name(&old.path);
            let dir_fd = match open_existing_dir_at(&root_fd, parent) {
                Ok(fd) => fd,
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound
                        || matches!(err.raw_os_error(), Some(libc::ENOTDIR)) =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("opening parent directory for stale entry {:?}", old.path)
                    });
                }
            };
            let c_name = CString::new(name)
                .with_context(|| format!("invalid stale entry name {:?}", old.path))?;
            // Inspect actual on-disk kind without following symlinks so interrupted dir<->file
            // replacements still retire cleanly while preserving nonempty operator directories.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `dir_fd` is a valid directory fd and `c_name` is NUL-terminated.
            if unsafe {
                libc::fstatat(
                    dir_fd.as_raw_fd(),
                    c_name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound {
                    continue;
                }
                return Err(err).with_context(|| format!("stating stale entry {:?}", old.path));
            }
            if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                // SAFETY: `dir_fd` is a valid directory fd and `c_name` is NUL-terminated.
                let rc = unsafe {
                    libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), libc::AT_REMOVEDIR)
                };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::NotFound
                        && !matches!(err.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST))
                    {
                        return Err(err)
                            .with_context(|| format!("removing stale directory {:?}", old.path));
                    }
                }
            } else {
                // SAFETY: `dir_fd` is a valid directory fd and `c_name` is NUL-terminated.
                let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::NotFound {
                        return Err(err)
                            .with_context(|| format!("removing stale file {:?}", old.path));
                    }
                }
            }
        }
    }

    // Create directories first without following symlinks in any ancestor component.
    for entry in &bundle.manifest.entries {
        if matches!(entry.kind, EntryKind::Dir) {
            ensure_dir_at(&root_fd, &entry.path)?;
        }
    }

    // Write files and symlinks relative to verified directory handles.
    for entry in &bundle.manifest.entries {
        if matches!(entry.kind, EntryKind::Dir) {
            continue;
        }
        let (parent, name) = split_parent_name(&entry.path);
        let parent_fd = ensure_dir_at(&root_fd, parent)?;
        let c_name = CString::new(name)
            .with_context(|| format!("invalid entry filename {:?}", entry.path))?;
        unlink_or_rmdir(parent_fd.as_raw_fd(), &c_name)
            .with_context(|| format!("replacing existing entry {:?}", entry.path))?;

        match &entry.kind {
            EntryKind::Dir => {}
            EntryKind::File { offset, size, .. } => {
                let start = *offset as usize;
                let end = start + *size as usize;
                let mode = (entry.mode & 0o777) as libc::mode_t;
                // SAFETY: `parent_fd` is a valid directory fd and `c_name` is a NUL-terminated filename.
                let fd = unsafe {
                    libc::openat(
                        parent_fd.as_raw_fd(),
                        c_name.as_ptr(),
                        libc::O_WRONLY
                            | libc::O_CREAT
                            | libc::O_EXCL
                            | libc::O_NOFOLLOW
                            | libc::O_CLOEXEC,
                        mode as libc::c_uint,
                    )
                };
                if fd < 0 {
                    return Err(io::Error::last_os_error())
                        .with_context(|| format!("creating file {:?}", entry.path));
                }
                // SAFETY: `fd` is a newly created regular file descriptor.
                let mut file = unsafe { fs::File::from_raw_fd(fd) };
                file.write_all(&bundle.payload[start..end])
                    .with_context(|| format!("writing file {:?}", entry.path))?;
                // SAFETY: `file` holds an open file descriptor; apply exact mode independent of umask.
                if unsafe { libc::fchmod(file.as_raw_fd(), mode) } != 0 {
                    return Err(io::Error::last_os_error())
                        .with_context(|| format!("setting permissions on {:?}", entry.path));
                }
            }
            EntryKind::Symlink {
                target: link_target,
            } => {
                let c_target = CString::new(link_target.as_str())
                    .with_context(|| format!("invalid symlink target {link_target:?}"))?;
                // SAFETY: `parent_fd` is a valid directory fd and both strings are NUL-terminated.
                let rc = unsafe {
                    libc::symlinkat(c_target.as_ptr(), parent_fd.as_raw_fd(), c_name.as_ptr())
                };
                if rc != 0 {
                    return Err(io::Error::last_os_error()).with_context(|| {
                        format!("creating symlink {:?} -> {link_target}", entry.path)
                    });
                }
            }
        }
    }

    // Publish final ownership before the success marker so an interrupted run retries and
    // repairs the ownership record instead of taking the marker fast path with stale claims.
    write_json_at(&root_fd, OWNED_FILE, &new_entries, "ownership record")?;
    let marker = ExtractMarker {
        hash: marker_value.to_string(),
        entries: new_entries,
    };
    write_json_at(&root_fd, MARKER_FILE, &marker, "bundle marker")?;
    Ok(())
}

#[cfg(not(unix))]
fn extract_to_dir_fallback(bundle: &Bundle, dest: &Path, marker_value: &str) -> anyhow::Result<()> {
    let marker_path = dest.join(MARKER_FILE);
    let existing = fs::symlink_metadata(&marker_path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .and_then(|_| fs::read_to_string(&marker_path).ok())
        .and_then(|s| serde_json::from_str::<ExtractMarker>(&s).ok());
    if let Some(ref m) = existing
        && m.hash == marker_value
        && dest.join(&bundle.manifest.config).is_file()
    {
        return Ok(());
    }
    if let Some((first, second)) = find_case_collision(&bundle.manifest.entries) {
        let probe_lo = dest.join(format!("{RESERVED_PREFIX}case-{}-a", std::process::id()));
        let probe_hi = dest.join(format!("{RESERVED_PREFIX}case-{}-A", std::process::id()));
        let _ = fs::remove_file(&probe_lo);
        let _ = fs::File::create(&probe_lo);
        let collides = fs::symlink_metadata(&probe_hi).is_ok();
        let _ = fs::remove_file(&probe_lo);
        if collides {
            bail!(
                "bundle entries {first:?} and {second:?} collide on case-insensitive filesystem {}",
                dest.display()
            );
        }
    }
    if fs::symlink_metadata(&marker_path).is_ok() {
        fs::remove_file(&marker_path)
            .with_context(|| format!("invalidating bundle marker {}", marker_path.display()))?;
    }
    for entry in &bundle.manifest.entries {
        if matches!(entry.kind, EntryKind::Dir) {
            let target = dest.join(&entry.path);
            fs::create_dir_all(&target)
                .with_context(|| format!("creating directory {}", target.display()))?;
        }
    }
    for entry in &bundle.manifest.entries {
        let target = dest.join(&entry.path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating parent directory {}", parent.display()))?;
        }
        match &entry.kind {
            EntryKind::Dir => {}
            EntryKind::File { offset, size, .. } => {
                let start = *offset as usize;
                let end = start + *size as usize;
                if fs::symlink_metadata(&target).is_ok() {
                    let _ = fs::remove_file(&target);
                }
                let mut file = fs::File::create(&target)
                    .with_context(|| format!("creating file {}", target.display()))?;
                file.write_all(&bundle.payload[start..end])
                    .with_context(|| format!("writing file {}", target.display()))?;
            }
            EntryKind::Symlink { .. } => {
                bail!(
                    "symlinks are not supported during extraction on this platform: {}",
                    entry.path
                );
            }
        }
    }
    let marker = ExtractMarker {
        hash: marker_value.to_string(),
        entries: bundle
            .manifest
            .entries
            .iter()
            .map(|e| MarkedEntry {
                path: e.path.clone(),
                is_dir: matches!(e.kind, EntryKind::Dir),
            })
            .collect(),
    };
    let json = serde_json::to_vec(&marker).context("serializing extraction marker")?;
    let tmp_path = dest.join(format!("{MARKER_FILE}.tmp-{}", std::process::id()));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .with_context(|| format!("creating temp marker {}", tmp_path.display()))?;
    f.write_all(&json)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp_path, &marker_path)
        .with_context(|| format!("publishing bundle marker {}", marker_path.display()))?;
    Ok(())
}

pub(crate) fn bundle_identity_hash(manifest: &Manifest) -> anyhow::Result<String> {
    let json = serde_json::to_vec(manifest).context("hashing bundle manifest")?;
    Ok(sha256_hex(&json))
}

fn has_windows_drive_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_reserved_metadata_path(rel: &str) -> bool {
    let first = rel.split('/').next().unwrap_or("").to_ascii_lowercase();
    first == MARKER_FILE || first == LOCK_FILE || first.starts_with(RESERVED_PREFIX)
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
            !is_reserved_metadata_path(&entry.path),
            "entry path {:?} uses reserved extraction metadata name",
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

    // Verify required config and optional php.ini resolve to regular files inside the bundle.
    ensure_resolves_to_file(manifest, &manifest.config, "config")?;
    if let Some(ini) = &manifest.php_ini {
        ensure_resolves_to_file(manifest, ini, "php.ini")?;
    }
    Ok(())
}

fn ensure_resolves_to_file(manifest: &Manifest, rel: &str, label: &str) -> anyhow::Result<()> {
    let mut by_path: HashMap<&str, &EntryKind> = HashMap::with_capacity(manifest.entries.len());
    let mut implicit_dirs: HashSet<&str> = HashSet::new();
    for entry in &manifest.entries {
        by_path.insert(entry.path.as_str(), &entry.kind);
        let mut cur = entry.path.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if !implicit_dirs.insert(parent) {
                break;
            }
            cur = parent;
        }
    }

    let mut pending: VecDeque<String> = rel
        .split('/')
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let mut resolved: Vec<String> = Vec::new();
    let mut hops = 0usize;
    let mut must_be_dir = false;

    while let Some(seg) = pending.pop_front() {
        match seg.as_str() {
            "" | "." => continue,
            ".." => {
                ensure!(
                    resolved.pop().is_some(),
                    "bundle {label} path {rel:?} escapes bundle root"
                );
                continue;
            }
            _ => {}
        }

        resolved.push(seg);
        let cur_rel = resolved.join("/");
        let is_last = pending.is_empty();
        match by_path.get(cur_rel.as_str()).copied() {
            Some(EntryKind::File { .. }) => {
                if is_last && !must_be_dir {
                    return Ok(());
                }
                bail!("bundle {label} path {rel:?} traverses non-directory {cur_rel:?}");
            }
            Some(EntryKind::Dir) => {
                if is_last {
                    bail!("bundle {label} path {rel:?} is a directory");
                }
            }
            Some(EntryKind::Symlink { target }) => {
                hops += 1;
                ensure!(
                    hops <= MAX_SYMLINK_DEPTH,
                    "bundle {label} path {rel:?} exceeded symlink depth limit"
                );
                ensure!(
                    !target.starts_with('/'),
                    "bundle {label} path {rel:?} follows absolute symlink"
                );
                if is_last && target.ends_with('/') {
                    must_be_dir = true;
                }
                resolved.pop();
                let parts: Vec<String> = target
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
                for part in parts.into_iter().rev() {
                    pending.push_front(part);
                }
            }
            None => {
                if !is_last && implicit_dirs.contains(cur_rel.as_str()) {
                    continue;
                }
                bail!("bundle is missing {label} file {rel:?}");
            }
        }
    }

    bail!("bundle {label} path {rel:?} is a directory")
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
            // Reject absolute symlinks cleanly even if Platform Component says RootDir.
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
