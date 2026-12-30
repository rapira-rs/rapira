use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rapira_net::ListenAddr;
use serde_json::Value;
use tests::{poll, server_log};

use super::spawn::{BOOT, Server, diagnostics, signal};

/// Polls `server.log` for `needle` until `deadline`.
pub fn wait_log_contains(srv: &Server, needle: &str, deadline: Duration) -> bool {
    let path = srv.dir.join("server.log");
    poll(deadline, || {
        std::fs::read_to_string(&path)
            .is_ok_and(|s| s.contains(needle))
            .then_some(())
    })
    .is_some()
}

/// Reads one complete pool snapshot per signal. A new search starts at the current end of the log.
fn with_status<T>(
    srv: &Server,
    pool: &str,
    what: &str,
    check: impl Fn(&str, &[&str]) -> Option<T>,
) -> T {
    let mut log = File::open(srv.log_file()).expect("open server.log");
    let header = format!("pool={pool} workers=");
    let worker = format!("pool={pool} worker=");
    let deadline = Instant::now() + BOOT;
    while Instant::now() < deadline {
        log.seek(SeekFrom::End(0))
            .expect("seek to the next snapshot");
        signal(srv.pid(), libc::SIGUSR1);
        let mut text = String::new();
        let snapshot = poll(deadline.saturating_duration_since(Instant::now()), || {
            log.read_to_string(&mut text).expect("read server.log");
            let (complete, _) = text.rsplit_once('\n')?;
            let mut lines = complete[complete.rfind(&header)?..].lines();
            let summary = lines.next()?;
            let count: usize = summary
                .strip_prefix(&header)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            let rows: Vec<_> = lines.filter(|line| line.contains(&worker)).collect();
            (rows.len() == count).then(|| check(summary, &rows))
        });
        match snapshot {
            Some(Some(result)) => return result,
            Some(None) => std::thread::sleep(Duration::from_millis(20)),
            None => break,
        }
    }
    panic!(
        "no {what} for pool {pool} within {BOOT:?}\n{}",
        diagnostics(srv)
    );
}

/// True when the status line shows an idle or active worker.
fn is_serving(line: &str) -> bool {
    line.contains(" state=idle ") || line.contains(" state=active ")
}

/// Waits until at least `count` workers in the pool are idle or active in one snapshot.
pub fn wait_serving(srv: &Server, pool: &str, count: usize) {
    with_status(srv, pool, &format!("{count} serving workers"), |_, rows| {
        let serving = rows.iter().filter(|line| is_serving(line)).count();
        (serving >= count).then_some(())
    });
}

/// Waits until every worker in the pool serves and has recycled its app, in one snapshot.
pub fn wait_recycled(srv: &Server, pool: &str) {
    with_status(srv, pool, "a recycle of every worker", |_, rows| {
        rows.iter()
            .all(|line| is_serving(line) && !line.contains(" recycles=0 "))
            .then_some(())
    });
}

/// Returns a fresh status line for worker zero of the first pool.
pub fn slot_line(srv: &Server, fragment: &str) -> String {
    with_status(srv, srv.first_pool, fragment, |_, rows| {
        rows.iter()
            .find(|line| line.contains(" worker=0 ") && line.contains(fragment))
            .map(|line| (*line).to_owned())
    })
}

/// Returns a fresh pool summary that contains `fragment`.
pub fn pool_line(srv: &Server, pool: &str, fragment: &str) -> String {
    with_status(srv, pool, fragment, |summary, _| {
        summary.contains(fragment).then(|| summary.to_owned())
    })
}

/// The listener of the `[grpc]` pool of `srv`.
pub fn listen(srv: &Server) -> ListenAddr {
    srv.grpc.clone().expect("the config has a [grpc] pool")
}

/// The context of each `call` record that `grpc/wire-worker.php` logged, in log order. The fixture logs before it answers, so a call that has its response is in the log.
pub fn calls(srv: &Server) -> Vec<Value> {
    server_log::app_contexts(&srv.log_file(), "call")
        .iter()
        .map(|c| serde_json::from_str(c).expect("a call record holds JSON"))
        .collect()
}

/// The server error record when the gRPC plugin returns an error.
pub fn plugin_error(srv: &Server) -> Option<String> {
    server_log::records(&srv.log_file())
        .into_iter()
        .find(|c| c.target == "rapira" && c.message.starts_with("plugin grpc"))
        .map(|c| c.message)
}

/// The `remote` that PHP reports for a client at `peer`. `Conn::open` connects from an unnamed unix socket, which PHP reports as `unix:NULL`.
pub fn logged_remote(peer: Option<SocketAddr>) -> String {
    peer.map_or_else(|| "unix:NULL".to_owned(), |addr| addr.to_string())
}

/// Files remaining under the server spool directory, polled until empty or 5 s pass.
/// Clients can receive the final response bytes before `seal()` unlinks the spool files.
pub fn spooled_files(srv: &Server) -> Vec<PathBuf> {
    let spool = srv
        .dir
        .join("uploads")
        .join(format!("rapira-spool-{}", srv.pid()));
    let entries = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
            .map(|e| e.expect("spool dir entry").path())
            .collect()
    };
    let read = || -> Vec<PathBuf> {
        let mut files = Vec::new();
        for subdir in entries(&spool) {
            files.extend(entries(&subdir));
        }
        files
    };
    poll(Duration::from_secs(5), || {
        Some(read()).filter(Vec::is_empty)
    })
    .unwrap_or_else(read)
}

/// Returns the bound HTTP/3 UDP socket address logged by `srv`.
pub fn logged_h3_udp_addr(srv: &Server) -> SocketAddr {
    poll(BOOT, || {
        let log = std::fs::read_to_string(srv.log_file()).ok()?;
        log.lines().find_map(|line| {
            if let Some((_, rest)) = line.split_once("http: listening on ") {
                return rest.strip_suffix(" (HTTP/3 UDP)")?.parse().ok();
            }
            let record: Value = serde_json::from_str(line).ok()?;
            if record["target"] != "http" {
                return None;
            }
            record["fields"]["message"]
                .as_str()?
                .strip_prefix("listening on ")?
                .strip_suffix(" (HTTP/3 UDP)")?
                .parse()
                .ok()
        })
    })
    .unwrap_or_else(|| panic!("HTTP/3 UDP listener address not logged"))
}
