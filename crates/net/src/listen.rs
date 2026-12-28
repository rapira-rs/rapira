use std::fs::{File, Permissions, TryLockError};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::Context;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

pub use rapira_config::ListenAddr;

/// Linux limits the backlog to `net.core.somaxconn`. https://man7.org/linux/man-pages/man2/listen.2.html
const LISTEN_BACKLOG: i32 = 65535;

/// A listening socket and its bound address.
#[derive(Debug)]
pub struct PreparedListener {
    pub(crate) fd: OwnedFd,
    pub(crate) addr: ListenAddr,
    /// Keeps the Unix lock file open until the listening socket closes so cooperating starters cannot unlink a live socket.
    pub(crate) lock: Option<File>,
}

impl PreparedListener {
    pub fn addr(&self) -> &ListenAddr {
        &self.addr
    }
}

/// Binds a nonblocking listener before the IO runtime starts.
pub fn bind(addr: &ListenAddr) -> anyhow::Result<PreparedListener> {
    match addr {
        ListenAddr::Tcp(addr) => bind_tcp(*addr),
        ListenAddr::Unix(path) => bind_unix(path),
    }
}

fn bind_tcp(addr: SocketAddr) -> anyhow::Result<PreparedListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))
        .with_context(|| format!("socket for {addr}"))?;
    socket.set_reuse_address(true)?;
    // Linux (sk_clone_lock) and macOS inherit TCP_NODELAY from the listening socket.
    socket.set_tcp_nodelay(true)?;
    socket
        .bind(&addr.into())
        .with_context(|| format!("bind {addr}"))?;
    socket
        .listen(LISTEN_BACKLOG)
        .with_context(|| format!("listen {addr}"))?;
    socket.set_nonblocking(true)?;
    let resolved = socket
        .local_addr()?
        .as_socket()
        .expect("inet socket has an inet local addr");
    let addr = ListenAddr::Tcp(resolved);
    Ok(PreparedListener {
        fd: socket.into(),
        addr,
        lock: None,
    })
}

fn remove_stale_socket(path: &Path, addr: &SockAddr) -> anyhow::Result<()> {
    let before = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        before.file_type().is_socket(),
        "{} is not a socket",
        path.display()
    );

    // On Linux a full backlog returns EAGAIN. Cooperating Rapira servers serialize on the lock file.
    let probe = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    probe.set_nonblocking(true)?;
    match probe.connect(addr) {
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => {}
        Err(e) if e.kind() != ErrorKind::WouldBlock => return Err(e.into()),
        _ => anyhow::bail!("another server is already listening on {}", path.display()),
    }
    let after = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        after.file_type().is_socket() && before.dev() == after.dev() && before.ino() == after.ino(),
        "socket changed while probing {}",
        path.display()
    );
    std::fs::remove_file(path)?;
    Ok(())
}

fn acquire_unix_lock(socket_path: &Path, lock_path: &Path) -> anyhow::Result<File> {
    for _ in 0..4 {
        // A replacement service account only needs read access to take the lock.
        let lock = match File::create_new(lock_path) {
            Ok(file) => file
                .set_permissions(Permissions::from_mode(0o644))
                .map(|()| file),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                match File::options()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(lock_path)
                {
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    result => result,
                }
            }
            result => result,
        }
        .with_context(|| format!("opening startup lock for {}", socket_path.display()))?;
        let open = lock.metadata()?;
        anyhow::ensure!(
            open.is_file(),
            "{} is not a regular file",
            lock_path.display()
        );
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                anyhow::bail!(
                    "another server is binding or already listening on {}",
                    socket_path.display()
                )
            }
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", socket_path.display()));
            }
        }
        // Confirm the lock file stayed at lock_path until flock succeeded.
        match std::fs::symlink_metadata(lock_path) {
            Ok(entry)
                if entry.is_file() && entry.dev() == open.dev() && entry.ino() == open.ino() =>
            {
                return Ok(lock);
            }
            Ok(_) => continue,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("checking {}", lock_path.display())),
        }
    }
    anyhow::bail!(
        "startup lock changed while binding {}",
        socket_path.display()
    )
}

fn bind_unix(path: &Path) -> anyhow::Result<PreparedListener> {
    let addr = SockAddr::unix(path)?;
    // Refuse existing non-socket paths before creating a sibling lock file.
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_socket() => {
            anyhow::bail!("{} is not a socket", path.display());
        }
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("checking {}", path.display()));
        }
        _ => {}
    }
    // Keep the lock file across restarts so all starters lock the same inode,
    // and hold the lock until the listening socket closes.
    let mut name = path.as_os_str().to_owned();
    name.push(".rapira-lock");
    let lock = acquire_unix_lock(path, Path::new(&name))?;
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    match socket.bind(&addr) {
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            remove_stale_socket(path, &addr)
                .with_context(|| format!("checking {}", path.display()))?;
            socket.bind(&addr)
        }
        result => result,
    }
    .with_context(|| format!("bind unix:{}", path.display()))?;
    // The parent directory controls access. A reverse proxy can run under a different uid.
    std::fs::set_permissions(path, Permissions::from_mode(0o666))?;
    socket.listen(LISTEN_BACKLOG)?;
    socket.set_nonblocking(true)?;
    let addr = ListenAddr::Unix(path.to_owned());
    Ok(PreparedListener {
        fd: socket.into(),
        addr,
        lock: Some(lock),
    })
}
