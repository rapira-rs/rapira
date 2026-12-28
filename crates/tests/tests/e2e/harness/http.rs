use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tests::wire::submit;
use tests::{Resp, StatusBody, drain_resp_deadline, req};

const METRICS_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";
const OBSERVABILITY_TIMEOUT: Duration = Duration::from_secs(10);

/// Send one HTTP/1.0 GET over a Unix socket.
pub fn unix_get(sock: &Path, target: &str) -> io::Result<StatusBody<Vec<u8>>> {
    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    write!(stream, "GET {target} HTTP/1.0\r\n\r\n")?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    parse_status_and_body(&raw).map(|StatusBody { status, body }| StatusBody {
        status,
        body: body.to_vec(),
    })
}

/// An HTTP/1.1 GET with `Connection: close`. The body is close-delimited, so the client needs no chunked or keep-alive parsing.
pub fn http_get(
    addr: SocketAddr,
    path: &str,
    timeout: Duration,
) -> io::Result<StatusBody<Vec<u8>>> {
    http_get_with_headers(addr, path, &[], timeout)
}

/// [`http_get`] plus extra request fields, written in the order given so a repeated name stays repeated on the wire.
pub fn http_get_with_headers(
    addr: SocketAddr,
    path: &str,
    fields: &[(&str, &str)],
    timeout: Duration,
) -> io::Result<StatusBody<Vec<u8>>> {
    let raw = http_get_raw(addr, path, fields, timeout)?;
    parse_status_and_body(&raw).map(|StatusBody { status, body }| StatusBody {
        status,
        body: body.to_vec(),
    })
}

/// The whole response with its head, for assertions about which fields reached the client.
pub fn http_get_raw(
    addr: SocketAddr,
    path: &str,
    fields: &[(&str, &str)],
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&addr, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n"
    )?;
    for (name, value) in fields {
        write!(s, "{name}: {value}\r\n")?;
    }
    write!(s, "\r\n")?;
    s.flush()?;
    let mut raw = Vec::new();
    if let Err(e) = s.read_to_end(&mut raw)
        && !(raw.is_empty() && e.kind() == io::ErrorKind::ConnectionReset)
    {
        return Err(e);
    }
    Ok(raw)
}

/// Like [`http_raw`], but returns the unparsed response bytes, for assertions on the header block itself.
pub fn http_raw_bytes(addr: SocketAddr, request: &[u8], timeout: Duration) -> io::Result<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&addr, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    s.write_all(request)?;
    s.flush()?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)?;
    Ok(raw)
}

/// Sends a request that the caller writes in full. The client adds no Host or Connection line.
pub fn http_raw(
    addr: SocketAddr,
    request: &[u8],
    timeout: Duration,
) -> io::Result<StatusBody<Vec<u8>>> {
    let raw = http_raw_bytes(addr, request, timeout)?;
    parse_status_and_body(&raw).map(|StatusBody { status, body }| StatusBody {
        status,
        body: body.to_vec(),
    })
}

/// A POST like [`http_get`], with a body. `content_type` is bytes, because a multipart boundary is opaque octets and obs-text is legal in a field value.
pub fn http_post(
    addr: SocketAddr,
    path: &str,
    content_type: &[u8],
    body: &[u8],
    timeout: Duration,
) -> io::Result<StatusBody<Vec<u8>>> {
    let mut req = Vec::new();
    write!(
        req,
        "POST {path} HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n"
    )?;
    req.extend_from_slice(b"Content-Type: ");
    req.extend_from_slice(content_type);
    write!(req, "\r\nContent-Length: {}\r\n\r\n", body.len())?;
    req.extend_from_slice(body);
    http_raw(addr, &req, timeout)
}

/// The status code and the body of a close-delimited response.
pub fn parse_status_and_body(raw: &[u8]) -> io::Result<StatusBody<&[u8]>> {
    if raw.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "closed before any response byte",
        ));
    }
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no header terminator"))?;
    let status_end = raw
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(head_end);
    let status_line = std::str::from_utf8(&raw[..status_end])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 status line"))?;
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no status code"))?;
    Ok(StatusBody {
        status: code,
        body: &raw[head_end + 4..],
    })
}

/// A request body of `len` bytes where byte i is i % 251. A dropped or reordered transport chunk changes the bytes.
pub fn patterned(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Per-thread outcome counters. `refused` means the listener closed, and `failed` means a non-200 response, a hang, or a corrupt reply. A connection drop counts in `dropped` and not in `failed`, because the balancer retries a dropped connection. It also records `last_err`.
#[derive(Default)]
pub struct Tally {
    pub ok: u64,
    pub refused: u64,
    pub failed: u64,
    /// Connections that closed without a response.
    pub dropped: u64,
    pub last_err: Option<String>,
}

/// Threads that send requests to the server until [`Storm::halt`].
pub struct Storm {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<Tally>>,
}

/// Starts `threads` threads. Each thread sends `GET /` in a loop until the halt. Only a 200 counts as ok.
pub fn storm(addr: SocketAddr, threads: usize) -> Storm {
    let stop = Arc::new(AtomicBool::new(false));
    let handles = (0..threads)
        .map(|_| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut tally = Tally::default();
                while !stop.load(Ordering::Relaxed) {
                    match http_get(addr, "/", Duration::from_secs(10)) {
                        Ok(StatusBody { status: 200, .. }) => tally.ok += 1,
                        Ok(StatusBody { status: code, .. }) => {
                            tally.failed += 1;
                            tally.last_err = Some(format!("status {code}"));
                        }
                        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                            tally.refused += 1;
                            tally.last_err = Some(e.to_string());
                        }
                        // connection drops: reset, zero-byte close, abort, closed write side
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::ConnectionAborted
                                    | io::ErrorKind::UnexpectedEof
                                    | io::ErrorKind::BrokenPipe
                            ) =>
                        {
                            tally.dropped += 1;
                            tally.last_err = Some(e.to_string());
                        }
                        Err(e) => {
                            tally.failed += 1;
                            tally.last_err = Some(e.to_string());
                        }
                    }
                }
                tally
            })
        })
        .collect();
    Storm {
        stop,
        threads: handles,
    }
}

impl Storm {
    pub fn halt(self) -> Tally {
        self.stop.store(true, Ordering::Relaxed);
        let mut total = Tally::default();
        for h in self.threads {
            if let Ok(t) = h.join() {
                total.ok += t.ok;
                total.refused += t.refused;
                total.failed += t.failed;
                total.dropped += t.dropped;
                if t.last_err.is_some() {
                    total.last_err = t.last_err;
                }
            }
        }
        total
    }
}

/// `threads` clients each issue `each` sequential `GET {path}`; returns `pick(body)` for every response.
pub fn fan_out<T: Send + 'static>(
    addr: SocketAddr,
    path: &'static str,
    threads: usize,
    each: usize,
    pick: fn(&str) -> T,
) -> Vec<T> {
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            std::thread::spawn(move || {
                let mut out = Vec::with_capacity(each);
                for _ in 0..each {
                    let StatusBody { status: code, body } =
                        http_get(addr, path, Duration::from_secs(10)).expect("fan_out GET");
                    let body = String::from_utf8_lossy(&body);
                    assert_eq!(code, 200, "got {body:?}");
                    out.push(pick(&body));
                }
                out
            })
        })
        .collect();
    let mut all = Vec::new();
    for h in handles {
        match h.join() {
            Ok(v) => all.extend(v),
            Err(e) => std::panic::resume_unwind(e),
        }
    }
    all
}

/// One response head that [`Conn::read_head`] read.
pub struct Head {
    pub status: u16,
    /// The fields in wire order: lowercase names, trimmed values.
    pub fields: Vec<(String, String)>,
}

/// An open connection for incremental reads. The read-to-EOF helpers block until the stream ends.
pub struct Conn {
    s: TcpStream,
    buf: Vec<u8>,
    consumed: usize,
}

impl Conn {
    pub fn open(addr: SocketAddr, timeout: Duration) -> io::Result<Self> {
        let s = TcpStream::connect_timeout(&addr, timeout)?;
        s.set_read_timeout(Some(Duration::from_millis(50)))?;
        s.set_write_timeout(Some(timeout))?;
        Ok(Self {
            s,
            buf: Vec::new(),
            consumed: 0,
        })
    }

    pub fn send(&mut self, request: &[u8]) -> io::Result<()> {
        self.s.write_all(request)?;
        self.s.flush()
    }

    /// Closes both directions of the connection, as a client that leaves in the middle of a response.
    pub fn leave(self) {
        let _ = self.s.shutdown(std::net::Shutdown::Both);
    }

    fn unread(&self) -> &[u8] {
        &self.buf[self.consumed..]
    }

    /// Reads one chunk into `self.buf` before `end`, returning `Ok(0)` on EOF.
    fn read_chunk(
        &mut self,
        end: Instant,
        timeout_msg: impl FnOnce(&[u8]) -> String,
    ) -> io::Result<usize> {
        loop {
            if Instant::now() >= end {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    timeout_msg(self.unread()),
                ));
            }
            let mut chunk = [0u8; 4096];
            match self.s.read(&mut chunk) {
                Ok(0) => return Ok(0),
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    return Ok(n);
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Reads bytes until `pat` appears after the consumed mark, or until `deadline` passes.
    fn fill_until(&mut self, pat: &[u8], deadline: Duration) -> io::Result<usize> {
        let end = Instant::now() + deadline;
        loop {
            if let Some(pos) = self.unread().windows(pat.len()).position(|w| w == pat) {
                return Ok(self.consumed + pos);
            }
            if self.read_chunk(end, |unread| {
                format!("no {pat:?} within {deadline:?}; buffered: {unread:?}")
            })? == 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("eof before {pat:?}; buffered: {:?}", self.unread()),
                ));
            }
        }
    }

    /// Reads one head block. Interim heads are separate blocks, so call again for the next one.
    pub fn read_head(&mut self, deadline: Duration) -> io::Result<Head> {
        let head_end = self.fill_until(b"\r\n\r\n", deadline)?;
        let head = &self.buf[self.consumed..head_end];
        let text = String::from_utf8_lossy(head).into_owned();
        self.consumed = head_end + 4;
        let mut lines = text.split("\r\n");
        let status = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bad status line in {text:?}"),
                )
            })?;
        let fields = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
            .collect();
        Ok(Head { status, fields })
    }

    /// Blocks until `pat` is on the wire while the response is still open. Consumes the bytes up to the end of `pat`.
    pub fn read_body_until(&mut self, pat: &[u8], deadline: Duration) -> io::Result<()> {
        let pos = self.fill_until(pat, deadline)?;
        self.consumed = pos + pat.len();
        Ok(())
    }

    /// Reads exactly `n` bytes, for content-length framing on a connection that stays open.
    pub fn read_n(&mut self, n: usize, deadline: Duration) -> io::Result<Vec<u8>> {
        let end = Instant::now() + deadline;
        while self.unread().len() < n {
            if self.read_chunk(end, |unread| {
                format!("{n} bytes not on the wire; buffered: {unread:?}")
            })? == 0
            {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof mid body"));
            }
        }
        let out = self.unread()[..n].to_vec();
        self.consumed += n;
        Ok(out)
    }

    /// Reads to EOF and returns everything unread.
    pub fn read_remaining(&mut self, deadline: Duration) -> io::Result<Vec<u8>> {
        let end = Instant::now() + deadline;
        while self.read_chunk(end, |_| "no eof in time".to_owned())? > 0 {}
        let rest = self.unread().to_vec();
        self.consumed = self.buf.len();
        Ok(rest)
    }
}

/// Sends one HTTP request on `addr` and panics on transport errors or timeout.
pub fn send_req(addr: SocketAddr, request: http::Request<Vec<u8>>) -> Resp {
    let uri = request.uri().to_string();
    let mut rx = submit(addr, request).unwrap_or_else(|e| panic!("HTTP {uri}: {e}"));
    drain_resp_deadline(&mut rx, Instant::now() + OBSERVABILITY_TIMEOUT)
        .unwrap_or_else(|| panic!("HTTP {uri}: no response within {OBSERVABILITY_TIMEOUT:?}"))
}

/// Sends one `GET` request for `path` on `addr` and panics on errors or timeout.
pub fn get(addr: SocketAddr, path: &str) -> Resp {
    send_req(addr, req(path))
}

/// Scrapes `/metrics` on `addr`, checks status and content type, and parses integer samples.
pub fn scrape(addr: SocketAddr) -> BTreeMap<String, u64> {
    let resp = get(addr, "/metrics");
    assert_eq!(resp.status(), 200, "{}", resp.body_string());
    assert_eq!(
        resp.header("content-type").as_deref(),
        Some(METRICS_TYPE),
        "{}",
        resp.body_string()
    );
    tests::metrics::samples(&resp.body_string())
}
