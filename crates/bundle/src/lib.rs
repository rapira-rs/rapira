mod archive;
mod embed;
mod temp;
pub mod vfs;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub use archive::{
    Bundle, Entry, EntryKind, ExtractedBundle, Manifest, PackOptions, decode, extract_to_dir,
    pack_dir, validate_relative_path,
};
pub use embed::{BaseBinary, find_embedded, has_embedded_bundle};
pub use vfs::{DirEntry, Vfs, VfsLookup, VfsMeta, VfsNode, VfsResolve};

static ACTIVE_VFS: OnceLock<Vfs> = OnceLock::new();

/// Installs the process-global in-memory VFS from a decoded bundle.
pub fn init_vfs(bundle: Bundle) -> &'static Vfs {
    ACTIVE_VFS.get_or_init(|| Vfs::from_bundle(bundle))
}

/// Returns the active process-global VFS, or `None` when running from the host filesystem.
pub fn vfs() -> Option<&'static Vfs> {
    ACTIVE_VFS.get()
}

fn read_vfs_file(path: &Path) -> Option<io::Result<&'static [u8]>> {
    vfs()?.lookup_io(path).map(|res| {
        res.and_then(|(_, node)| match node {
            VfsNode::File { data, .. } => Ok(data.as_ref()),
            VfsNode::Dir { .. } => Err(io::Error::from(io::ErrorKind::IsADirectory)),
            VfsNode::Symlink { .. } => Err(io::Error::other("symlink loop")),
        })
    })
}

/// Reads a file from the active VFS when `path` targets the virtual mount, otherwise from disk.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    if let Some(res) = read_vfs_file(path) {
        return res.map(<[u8]>::to_vec);
    }
    std::fs::read(path)
}

/// Reads a UTF-8 file from the active VFS when `path` targets the virtual mount, otherwise from disk.
pub fn read_to_string(path: &Path) -> io::Result<String> {
    if let Some(res) = read_vfs_file(path) {
        let bytes = res?;
        return std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
    }
    std::fs::read_to_string(path)
}

/// Resolves `path` in the active VFS when it targets `/app`, or calls `std::fs::canonicalize`.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    if let Some(res) = vfs().and_then(|v| v.lookup_io(path)) {
        return res.map(|(canonical, _)| PathBuf::from(canonical));
    }
    std::fs::canonicalize(path)
}

/// Returns VFS metadata when `path` targets `/app`, or `None` when outside `/app`.
pub fn vfs_stat(path: &Path) -> Option<io::Result<VfsMeta>> {
    vfs()?
        .lookup_io(path)
        .map(|res| res.map(|(_, node)| node.meta()))
}
