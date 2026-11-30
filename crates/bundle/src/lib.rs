mod archive;
mod embed;
pub mod vfs;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use bytes::Bytes;

pub use archive::{
    Bundle, Entry, EntryKind, ExtractedBundle, Manifest, PackOptions, decode, extract_to_dir,
    pack_dir, validate_relative_path,
};
pub use embed::{
    binary_has_embedded_bundle, embed_into_binary, has_embedded_bundle, load_embedded,
};
pub use vfs::{
    DEFAULT_MOUNT, DirEntry, GLOB_BRACE, GLOB_MARK, GLOB_NOCHECK, GLOB_NOESCAPE, GLOB_NOSORT,
    GLOB_ONLYDIR, GlobLookup, Vfs, VfsDirError, VfsLookup, VfsMeta, VfsNode,
};

/// Section name embedded into ELF and Mach-O executables via `libsui`.
pub const SECTION_NAME: &str = "rapira_app";

static ACTIVE_VFS: OnceLock<Vfs> = OnceLock::new();

/// Installs the process-global in-memory VFS from a decoded bundle.
pub fn init_vfs(bundle: &Bundle) -> &'static Vfs {
    ACTIVE_VFS.get_or_init(|| Vfs::from_bundle(bundle))
}

/// Returns the active process-global VFS, or `None` when running from the host filesystem.
pub fn vfs() -> Option<&'static Vfs> {
    ACTIVE_VFS.get()
}

/// Reads a file from the active VFS when `path` targets the virtual mount, otherwise from disk.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    if let Some(res) = vfs_open_file(path) {
        return res.map(|(bytes, _)| bytes.to_vec());
    }
    std::fs::read(path)
}

/// Reads a UTF-8 file from the active VFS when `path` targets the virtual mount, otherwise from disk.
pub fn read_to_string(path: &Path) -> io::Result<String> {
    if let Some(res) = vfs_open_file(path) {
        let (bytes, _) = res?;
        return String::from_utf8(bytes.to_vec())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
    }
    std::fs::read_to_string(path)
}

/// Resolves `path` in the active VFS when it targets the virtual mount, otherwise via `std::fs::canonicalize`.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    if let Some(vfs) = vfs()
        && let Some(raw) = path.to_str()
    {
        match vfs.lookup(raw, None, true) {
            VfsLookup::Outside => {}
            VfsLookup::NotFound => return Err(io::Error::from(io::ErrorKind::NotFound)),
            VfsLookup::Loop => return Err(io::Error::other("symlink loop")),
            VfsLookup::Found { canonical, .. } => return Ok(PathBuf::from(canonical)),
        }
    }
    std::fs::canonicalize(path)
}

/// Returns VFS metadata when `path` targets the active virtual mount, or `None` when outside `/app`.
pub fn vfs_stat(path: &Path) -> Option<io::Result<VfsMeta>> {
    let vfs = vfs()?;
    let raw = path.to_str()?;
    match vfs.lookup(raw, None, true) {
        VfsLookup::Outside => None,
        VfsLookup::NotFound => Some(Err(io::Error::from(io::ErrorKind::NotFound))),
        VfsLookup::Loop => Some(Err(io::Error::other("symlink loop"))),
        VfsLookup::Found { node, .. } => Some(Ok(node.meta())),
    }
}

/// Opens a regular file from the active VFS when `path` targets `/app`, returning its bytes and metadata.
pub fn vfs_open_file(path: &Path) -> Option<io::Result<(Bytes, VfsMeta)>> {
    let vfs = vfs()?;
    let raw = path.to_str()?;
    match vfs.lookup(raw, None, true) {
        VfsLookup::Outside => None,
        VfsLookup::NotFound => Some(Err(io::Error::from(io::ErrorKind::NotFound))),
        VfsLookup::Loop => Some(Err(io::Error::other("symlink loop"))),
        VfsLookup::Found { node, .. } => match node {
            VfsNode::File { data, meta } => Some(Ok((data.clone(), *meta))),
            VfsNode::Dir { .. } => Some(Err(io::Error::from(io::ErrorKind::IsADirectory))),
            VfsNode::Symlink { .. } => Some(Err(io::Error::other("symlink loop"))),
        },
    }
}
