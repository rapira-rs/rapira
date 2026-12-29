use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;

mod listen;
pub mod tls;
pub use listen::{ListenAddr, PreparedListener, bind};
pub use tls::TlsInfo;

/// Address of either end of a connection. A Unix peer can be unnamed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerAddr {
    Inet(SocketAddr),
    Unix(Option<PathBuf>),
}

/// The accepted connections of one listener. Dropping the owner cuts open connections.
#[derive(Default)]
pub struct Connections(watch::Sender<()>);

impl Connections {
    pub fn spawn(&self, connection: impl Future<Output = ()> + Send + 'static) {
        let mut cut = self.0.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cut.changed() => {}
                () = connection => {}
            }
        });
    }

    /// Waits for open connections to close within `grace`.
    pub async fn drain(&self, grace: Duration) -> bool {
        tokio::time::timeout(grace, self.0.closed()).await.is_ok()
    }
}

/// Starts a connection for each raw nonblocking socket that [`PreparedListener::run`] accepts.
/// Accepted sockets are not registered on the accept reactor, so callers can register them on the
/// current Tokio runtime or move them to a dedicated IO shard runtime.
pub trait Serve {
    fn spawn_tcp(&self, stream: std::net::TcpStream, peer: SocketAddr);
    fn spawn_unix(&self, stream: std::os::unix::net::UnixStream, peer: Option<PathBuf>);
}

enum RawSocket {
    Tcp(AsyncFd<std::net::TcpListener>),
    Unix(AsyncFd<std::os::unix::net::UnixListener>),
}

/// Caps one raw accept burst so the accept loop yields to check `stop` under continuous connection churn.
const ACCEPT_BATCH_LIMIT: usize = 64;

/// Retries recoverable accept failures after this delay.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Logs sustained EMFILE or ENFILE accept failures at most once per interval.
const FD_LIMIT_LOG_INTERVAL: Duration = Duration::from_secs(5);

impl PreparedListener {
    /// Accepts nonblocking connections until `stop` is true or its sender closes.
    pub async fn run(self, mut stop: watch::Receiver<bool>, serve: &impl Serve) -> Result<()> {
        let Self { fd, addr, lock } = self;
        let result = {
            let accept = async {
                let socket = match addr {
                    ListenAddr::Tcp(_) => {
                        // SAFETY: `std::net::TcpListener` owns its descriptor for the lifetime of `AsyncFd`.
                        unsafe {
                            AsyncFd::register_with_interest(
                                std::net::TcpListener::from(fd),
                                Interest::READABLE,
                            )
                        }
                        .map(RawSocket::Tcp)
                        .map_err(std::io::Error::from)
                    }
                    ListenAddr::Unix(_) => {
                        // SAFETY: `std::os::unix::net::UnixListener` owns its descriptor for the lifetime of `AsyncFd`.
                        unsafe {
                            AsyncFd::register_with_interest(
                                std::os::unix::net::UnixListener::from(fd),
                                Interest::READABLE,
                            )
                        }
                        .map(RawSocket::Unix)
                        .map_err(std::io::Error::from)
                    }
                }
                .with_context(|| format!("registering listener on {addr}"))?;

                let mut last_fd_limit_log = None;
                loop {
                    let step = match &socket {
                        RawSocket::Tcp(l) => {
                            accept_batch(l, |raw| {
                                let (stream, peer) = accept_tcp(raw)?;
                                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                                let _ = stream.set_nodelay(true);
                                serve.spawn_tcp(stream, peer);
                                Ok(())
                            })
                            .await
                        }
                        RawSocket::Unix(l) => {
                            accept_batch(l, |raw| {
                                let (stream, peer) = accept_unix(raw)?;
                                serve.spawn_unix(stream, peer);
                                Ok(())
                            })
                            .await
                        }
                    };
                    let Err(AcceptFailure { err, kind }) = step else {
                        last_fd_limit_log = None;
                        continue;
                    };
                    match kind {
                        AcceptError::Fatal => {
                            return Err(err).with_context(|| format!("listener failed on {addr}"));
                        }
                        AcceptError::Skipped => {
                            tracing::debug!(target: "net", "accept skipped on {addr}: {err}");
                            continue;
                        }
                        AcceptError::FdLimit => {
                            if should_log_fd_limit(&mut last_fd_limit_log, Instant::now()) {
                                tracing::error!(target: "net", "accept failed on {addr}: {err}");
                            }
                        }
                        AcceptError::Transient => {
                            tracing::warn!(target: "net", "accept failed on {addr}: {err}");
                        }
                    }
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                }
            };
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => Ok(()),
                result = accept => result,
            }
        };
        // Close the listening socket before releasing the Unix lock so a restarting server sees ECONNREFUSED.
        drop(lock);
        result
    }
}

struct AcceptFailure {
    err: std::io::Error,
    kind: AcceptError,
}

async fn accept_batch<L, F>(l: &AsyncFd<L>, mut accept_one: F) -> Result<(), AcceptFailure>
where
    L: AsRawFd,
    F: FnMut(&L) -> std::io::Result<()>,
{
    let mut guard = l.readable().await.map_err(|err| AcceptFailure {
        kind: classify_accept_error(&err),
        err,
    })?;
    for _ in 0..ACCEPT_BATCH_LIMIT {
        match guard.try_io(|inner| accept_one(inner.get_ref())) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                let kind = classify_accept_error(&err);
                if kind == AcceptError::Skipped {
                    // Readiness stays set on non-WouldBlock errors; yield so `select!` can observe `stop`.
                    drop(guard);
                    tokio::task::yield_now().await;
                }
                return Err(AcceptFailure { err, kind });
            }
            Err(_would_block) => return Ok(()),
        }
    }
    // Yield after a full burst so `select!` can observe `stop`.
    drop(guard);
    tokio::task::yield_now().await;
    Ok(())
}

/// Accepts one socket with `SOCK_NONBLOCK | SOCK_CLOEXEC` in one syscall on Linux.
/// https://man7.org/linux/man-pages/man2/accept4.2.html
#[cfg(target_os = "linux")]
fn accept4(listener: &impl AsRawFd) -> std::io::Result<(std::os::fd::OwnedFd, socket2::SockAddr)> {
    use std::os::fd::{FromRawFd, OwnedFd};

    // SAFETY: `accept4` initializes `addr` and writes its length into `len` on success.
    unsafe {
        socket2::SockAddr::try_init(|addr, len| {
            let fd = libc::accept4(
                listener.as_raw_fd(),
                addr.cast::<libc::sockaddr>(),
                len,
                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            );
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `accept4` returned a fresh owned socket descriptor.
            Ok(OwnedFd::from_raw_fd(fd))
        })
    }
}

#[cfg(target_os = "linux")]
fn accept_tcp(l: &std::net::TcpListener) -> std::io::Result<(std::net::TcpStream, SocketAddr)> {
    let (fd, peer) = accept4(l)?;
    let peer = peer
        .as_socket()
        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EAFNOSUPPORT))?;
    Ok((std::net::TcpStream::from(fd), peer))
}

#[cfg(not(target_os = "linux"))]
fn accept_tcp(l: &std::net::TcpListener) -> std::io::Result<(std::net::TcpStream, SocketAddr)> {
    let (stream, peer) = l.accept()?;
    stream.set_nonblocking(true)?;
    Ok((stream, peer))
}

#[cfg(target_os = "linux")]
fn accept_unix(
    l: &std::os::unix::net::UnixListener,
) -> std::io::Result<(std::os::unix::net::UnixStream, Option<PathBuf>)> {
    let (fd, peer) = accept4(l)?;
    let path = peer.as_pathname().map(std::path::Path::to_path_buf);
    Ok((std::os::unix::net::UnixStream::from(fd), path))
}

#[cfg(not(target_os = "linux"))]
fn accept_unix(
    l: &std::os::unix::net::UnixListener,
) -> std::io::Result<(std::os::unix::net::UnixStream, Option<PathBuf>)> {
    let (stream, peer) = l.accept()?;
    stream.set_nonblocking(true)?;
    let path = peer.as_pathname().map(std::path::Path::to_path_buf);
    Ok((stream, path))
}

fn should_log_fd_limit(last_logged: &mut Option<Instant>, now: Instant) -> bool {
    if last_logged.is_some_and(|prev| now.saturating_duration_since(prev) < FD_LIMIT_LOG_INTERVAL) {
        return false;
    }
    *last_logged = Some(now);
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcceptError {
    Fatal,
    Skipped,
    FdLimit,
    Transient,
}

// Linux accept() also reports network errors from individual connections. https://man7.org/linux/man-pages/man2/accept.2.html
fn classify_accept_error(e: &std::io::Error) -> AcceptError {
    match e.raw_os_error() {
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK) => AcceptError::Fatal,
        Some(libc::EMFILE | libc::ENFILE) => AcceptError::FdLimit,
        _ if matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::Interrupted
        ) =>
        {
            AcceptError::Skipped
        }
        _ => AcceptError::Transient,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Case {
        name: &'static str,
        error: std::io::Error,
        want: AcceptError,
    }

    /// Only an error that proves the listener is unusable ends the accept loop, and FD limits log at error level.
    #[test]
    fn accept_errors_are_classified_for_loop_control() {
        let cases = [
            Case {
                name: "EBADF proves the listener descriptor is gone",
                error: std::io::Error::from_raw_os_error(libc::EBADF),
                want: AcceptError::Fatal,
            },
            Case {
                name: "EINVAL means the socket is not listening",
                error: std::io::Error::from_raw_os_error(libc::EINVAL),
                want: AcceptError::Fatal,
            },
            Case {
                name: "ENOTSOCK means the descriptor is not a socket",
                error: std::io::Error::from_raw_os_error(libc::ENOTSOCK),
                want: AcceptError::Fatal,
            },
            Case {
                name: "EMFILE is the open file limit of the process",
                error: std::io::Error::from_raw_os_error(libc::EMFILE),
                want: AcceptError::FdLimit,
            },
            Case {
                name: "ENFILE is the open file limit of the system",
                error: std::io::Error::from_raw_os_error(libc::ENFILE),
                want: AcceptError::FdLimit,
            },
            Case {
                name: "ECONNABORTED concerns one connection",
                error: std::io::Error::from_raw_os_error(libc::ECONNABORTED),
                want: AcceptError::Skipped,
            },
            Case {
                name: "ECONNRESET concerns one connection",
                error: std::io::Error::from_raw_os_error(libc::ECONNRESET),
                want: AcceptError::Skipped,
            },
            Case {
                name: "EINTR retries without sleeping",
                error: std::io::Error::from_raw_os_error(libc::EINTR),
                want: AcceptError::Skipped,
            },
            Case {
                name: "ENOMEM is a transient error that warns and backs off",
                error: std::io::Error::from_raw_os_error(libc::ENOMEM),
                want: AcceptError::Transient,
            },
        ];
        for case in cases {
            assert_eq!(
                classify_accept_error(&case.error),
                case.want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn fd_limit_error_logs_are_rate_limited_until_interval_or_reset() {
        struct Case {
            name: &'static str,
            offset: Duration,
            reset: bool,
            want: bool,
        }

        let start = Instant::now();
        let cases = [
            Case {
                name: "first hit logs immediately",
                offset: Duration::ZERO,
                reset: false,
                want: true,
            },
            Case {
                name: "hit after one backoff is suppressed",
                offset: Duration::from_millis(100),
                reset: false,
                want: false,
            },
            Case {
                name: "hit just before the interval is suppressed",
                offset: Duration::from_millis(4_999),
                reset: false,
                want: false,
            },
            Case {
                name: "hit at the interval logs again",
                offset: Duration::from_secs(5),
                reset: false,
                want: true,
            },
            Case {
                name: "hit right after the second log is suppressed",
                offset: Duration::from_millis(5_100),
                reset: false,
                want: false,
            },
            Case {
                name: "hit after a clean accept logs immediately",
                offset: Duration::from_millis(5_200),
                reset: true,
                want: true,
            },
        ];

        let mut last_logged = None;
        for case in cases {
            if case.reset {
                last_logged = None;
            }
            assert_eq!(
                should_log_fd_limit(&mut last_logged, start + case.offset),
                case.want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn skipped_accept_yields_so_stop_is_observed() {
        struct Case {
            name: &'static str,
            errno: i32,
        }
        let cases = [
            Case {
                name: "ECONNABORTED yields to stop",
                errno: libc::ECONNABORTED,
            },
            Case {
                name: "ECONNRESET yields to stop",
                errno: libc::ECONNRESET,
            },
            Case {
                name: "EINTR yields to stop",
                errno: libc::EINTR,
            },
        ];

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        for case in cases {
            rt.block_on(async {
                use std::io::Write as _;

                let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
                reader.set_nonblocking(true).unwrap();
                writer.write_all(b"x").unwrap();
                // SAFETY: `reader` owns its descriptor for the lifetime of `AsyncFd`.
                let async_fd =
                    unsafe { AsyncFd::register_with_interest(reader, Interest::READABLE) }.unwrap();

                let (stop_tx, mut stop_rx) = watch::channel(false);
                let mut calls = 0usize;
                let accept = async {
                    loop {
                        let step = accept_batch(&async_fd, |_| {
                            calls += 1;
                            if calls == 2 {
                                stop_tx.send_replace(true);
                            }
                            Err(std::io::Error::from_raw_os_error(case.errno))
                        })
                        .await;
                        assert!(
                            step.is_err_and(|f| f.kind == AcceptError::Skipped),
                            "{}",
                            case.name
                        );
                        if calls >= 10 {
                            return "starved";
                        }
                    }
                };
                let outcome = tokio::select! {
                    biased;
                    _ = stop_rx.wait_for(|&s| s) => "stopped",
                    res = accept => res,
                };
                assert_eq!(outcome, "stopped", "{}", case.name);
            });
        }
    }
}
