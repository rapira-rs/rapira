//! End-to-end HTTP/2 tests for ALPN, h2c, multiplexing, 103 Early Hints, trailers, flow control, cancellation, keepalive, and drain.

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use h2::Reason;
use http::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, EXPECT, HOST, LINK,
};
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use rapira_config::Mode;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SerialNumber};
use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tests::fixture;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;

use crate::harness::{Spawn, stop};
use rapira_config::ListenAddr;

const IO_TIMEOUT: Duration = Duration::from_secs(10);
static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct CertDir {
    path: PathBuf,
    ca_pem: Vec<u8>,
    server_cert: PathBuf,
    server_key: PathBuf,
    client_ca: PathBuf,
    client_cert_pem: Vec<u8>,
    client_key_pem: Vec<u8>,
    client_fingerprint: String,
}

impl Drop for CertDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

impl CertDir {
    fn create() -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rapira-h2-e2e-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create cert temp dir");

        let mut ca_params = CertificateParams::new(Vec::new()).expect("CA params");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "Rapira H2 E2E CA");
        let ca_key = KeyPair::generate().expect("CA key");
        let ca_cert = ca_params.self_signed(&ca_key).expect("CA cert");
        let ca_issuer = Issuer::new(ca_params, ca_key);

        let mut server_params =
            CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("server params");
        server_params.serial_number = Some(SerialNumber::from_slice(&[0x01, 0x02]));
        let server_key = KeyPair::generate().expect("server key");
        let server = server_params
            .signed_by(&server_key, &ca_issuer)
            .expect("server cert");

        let mut client_params =
            CertificateParams::new(vec!["client.local".to_owned()]).expect("client params");
        client_params.serial_number = Some(SerialNumber::from_slice(&[0x00, 0x7b, 0x10]));
        client_params
            .distinguished_name
            .push(DnType::OrganizationName, "Rapira H2 Org");
        let client_key = KeyPair::generate().expect("client key");
        let client = client_params
            .signed_by(&client_key, &ca_issuer)
            .expect("client cert");

        let ca_pem = ca_cert.pem().into_bytes();
        let server_cert = path.join("server.pem");
        let server_key_path = path.join("server.key");
        let client_ca = path.join("client-ca.pem");
        std::fs::write(&server_cert, server.pem()).expect("write server cert");
        std::fs::write(&server_key_path, server_key.serialize_pem()).expect("write server key");
        std::fs::write(&client_ca, &ca_pem).expect("write client CA");

        Self {
            path,
            ca_pem,
            server_cert,
            server_key: server_key_path,
            client_ca,
            client_cert_pem: client.pem().into_bytes(),
            client_key_pem: client_key.serialize_pem().into_bytes(),
            client_fingerprint: hex_lower(&Sha256::digest(client.der().as_ref())),
        }
    }

    fn tls_extra(&self, extra_http2: &str) -> String {
        format!(
            "[http.tls]\ncert = {:?}\nkey = {:?}\n{extra_http2}",
            self.server_cert, self.server_key
        )
    }

    fn mtls_extra(&self, extra_http2: &str) -> String {
        format!(
            "[http.tls]\ncert = {:?}\nkey = {:?}\nclient_ca = {:?}\nclient_auth = \"required\"\n{extra_http2}",
            self.server_cert, self.server_key, self.client_ca
        )
    }

    fn connector(&self, alpn: &[&[u8]], with_client_cert: bool) -> TlsConnector {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut roots = RootCertStore::empty();
        for item in CertificateDer::pem_slice_iter(&self.ca_pem) {
            roots.add(item.expect("ca cert")).expect("add ca");
        }
        let builder = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_root_certificates(roots);
        let mut cfg = if with_client_cert {
            let certs: Vec<_> = CertificateDer::pem_slice_iter(&self.client_cert_pem)
                .map(|c| c.expect("client cert"))
                .collect();
            let key = PrivateKeyDer::from_pem_slice(&self.client_key_pem).expect("client key");
            builder
                .with_client_auth_cert(certs, key)
                .expect("client auth")
        } else {
            builder.with_no_client_auth()
        };
        cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        TlsConnector::from(Arc::new(cfg))
    }
}

struct H2Resp {
    informational: Vec<http::Response<()>>,
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
    trailers: Option<HeaderMap>,
}

async fn connect_h2_tls(
    addr: SocketAddr,
    certs: &CertDir,
    with_client_cert: bool,
) -> Result<(
    h2::client::SendRequest<Bytes>,
    JoinHandle<()>,
    Option<String>,
)> {
    let tcp = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(addr)).await??;
    let name = ServerName::try_from("localhost")?;
    let tls = tokio::time::timeout(
        IO_TIMEOUT,
        certs
            .connector(&[b"h2", b"http/1.1"], with_client_cert)
            .connect(name, tcp),
    )
    .await??;
    let negotiated = tls
        .get_ref()
        .1
        .alpn_protocol()
        .and_then(|p| std::str::from_utf8(p).ok())
        .map(ToOwned::to_owned);
    let (client, conn) = tokio::time::timeout(IO_TIMEOUT, h2::client::handshake(tls)).await??;
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok((client, driver, negotiated))
}

async fn connect_h2c_tcp(
    addr: SocketAddr,
) -> Result<(h2::client::SendRequest<Bytes>, JoinHandle<()>)> {
    let tcp = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(addr)).await??;
    let (client, conn) = tokio::time::timeout(IO_TIMEOUT, h2::client::handshake(tcp)).await??;
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok((client, driver))
}

async fn read_h2_response(mut resp_fut: h2::client::ResponseFuture) -> Result<H2Resp> {
    let mut informational = Vec::new();
    while let Some(res) = tokio::time::timeout(
        IO_TIMEOUT,
        std::future::poll_fn(|cx| resp_fut.poll_informational(cx)),
    )
    .await?
    {
        informational.push(res?);
    }
    let resp = tokio::time::timeout(IO_TIMEOUT, resp_fut).await??;
    let status = resp.status();
    let headers = resp.headers().clone();
    let mut recv = resp.into_body();
    let mut body = Vec::new();
    while let Some(chunk) = tokio::time::timeout(IO_TIMEOUT, recv.data()).await? {
        let chunk = chunk?;
        recv.flow_control().release_capacity(chunk.len())?;
        body.extend_from_slice(&chunk);
    }
    let trailers = tokio::time::timeout(IO_TIMEOUT, recv.trailers()).await??;
    Ok(H2Resp {
        informational,
        status,
        headers,
        body,
        trailers,
    })
}

async fn h2_get(client: &mut h2::client::SendRequest<Bytes>, uri: &str) -> Result<H2Resp> {
    let req = Request::builder().method(Method::GET).uri(uri).body(())?;
    let (resp_fut, _) = client.send_request(req, true)?;
    read_h2_response(resp_fut).await
}

async fn h1_tls_get(
    addr: SocketAddr,
    certs: &CertDir,
    with_client_cert: bool,
    path: &str,
) -> Result<(Option<String>, StatusCode, Vec<u8>)> {
    let tcp = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(addr)).await??;
    let name = ServerName::try_from("localhost")?;
    let tls = tokio::time::timeout(
        IO_TIMEOUT,
        certs
            .connector(&[b"http/1.1"], with_client_cert)
            .connect(name, tcp),
    )
    .await??;
    let negotiated = tls
        .get_ref()
        .1
        .alpn_protocol()
        .and_then(|p| std::str::from_utf8(p).ok())
        .map(ToOwned::to_owned);
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(HOST, "localhost")
        .body(Full::new(Bytes::new()))?;
    let resp = tokio::time::timeout(IO_TIMEOUT, send.send_request(req)).await??;
    let status = resp.status();
    let body = resp.into_body().collect().await?.to_bytes().to_vec();
    drop(send);
    driver.abort();
    let _ = driver.await;
    Ok((negotiated, status, body))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_tls_alpn_opt_in_and_mtls() -> Result<()> {
    let certs = CertDir::create();

    // 1. TLS without [http.http2] stays http/1.1 only.
    let srv_h1 = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(&certs.tls_extra(""))
        .spawn();
    let tcp = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(srv_h1.addr)).await??;
    let tls = tokio::time::timeout(
        IO_TIMEOUT,
        certs
            .connector(&[b"h2", b"http/1.1"], false)
            .connect(ServerName::try_from("localhost")?, tcp),
    )
    .await??;
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));
    drop(tls);
    let tcp_h2_only = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(srv_h1.addr)).await??;
    if let Ok(tls_h2_only) = tokio::time::timeout(
        IO_TIMEOUT,
        certs
            .connector(&[b"h2"], false)
            .connect(ServerName::try_from("localhost")?, tcp_h2_only),
    )
    .await?
    {
        assert_ne!(tls_h2_only.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
    }
    let (h1_proto, h1_status, h1_body) = h1_tls_get(srv_h1.addr, &certs, false, "/inspect").await?;
    assert_eq!(h1_proto.as_deref(), Some("http/1.1"));
    assert_eq!(h1_status, StatusCode::OK);
    let h1_json: Value = serde_json::from_slice(&h1_body)?;
    assert_eq!(h1_json["protocol"], "HTTP/1.1");
    let _ = stop(srv_h1).await;

    // 2. TLS + [http.http2] + required mTLS serves both h2 and http/1.1 on one listener.
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(&certs.mtls_extra("[http.http2]\n"))
        .spawn();
    let (mut client, driver, negotiated) = connect_h2_tls(srv.addr, &certs, true).await?;
    assert_eq!(negotiated.as_deref(), Some("h2"));
    let resp = h2_get(&mut client, "https://localhost:8443/inspect?a=1").await?;
    assert_eq!(resp.status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&resp.body)?;
    assert_eq!(json["protocol"], "HTTP/2");
    assert_eq!(json["target"], "/inspect?a=1");
    assert_eq!(json["authority"], "localhost:8443");
    assert_eq!(json["uri"], "https://localhost:8443/inspect?a=1");
    assert_eq!(json["tls"]["negotiatedProtocol"], "h2");
    assert_eq!(json["tls"]["certSerial"], "7b10");
    assert_eq!(json["tls"]["certOrganization"], "Rapira H2 Org");
    assert_eq!(json["tls"]["certFingerprint"], certs.client_fingerprint);

    let (co_proto, co_status, co_body) = h1_tls_get(srv.addr, &certs, true, "/inspect").await?;
    assert_eq!(co_proto.as_deref(), Some("http/1.1"));
    assert_eq!(co_status, StatusCode::OK);
    let co_json: Value = serde_json::from_slice(&co_body)?;
    assert_eq!(co_json["protocol"], "HTTP/1.1");
    assert_eq!(co_json["tls"]["negotiatedProtocol"], "http/1.1");

    drop(client);
    driver.abort();
    let _ = driver.await;
    let _ = stop(srv).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_worker_mode_sets_cgi_protocol_host_and_https() -> Result<()> {
    let certs = CertDir::create();
    let srv = Spawn::http(Mode::Worker, fixture("http2/worker.php"))
        .http_extra(&certs.tls_extra("[http.http2]\n"))
        .spawn();
    let (mut client, driver, negotiated) = connect_h2_tls(srv.addr, &certs, false).await?;
    assert_eq!(negotiated.as_deref(), Some("h2"));

    let resp = h2_get(&mut client, "https://example.local:9443/worker-path?x=2").await?;
    assert_eq!(resp.status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&resp.body)?;
    assert_eq!(json["protocol"], "HTTP/2.0");
    assert_eq!(json["host"], "example.local:9443");
    assert_eq!(json["https"], "on");
    assert_eq!(json["scheme"], "https");
    assert_eq!(json["uri"], "/worker-path?x=2");

    drop(client);
    driver.abort();
    let _ = driver.await;
    let _ = stop(srv).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_h2c_tcp_unix_and_short_http10_coexistence() -> Result<()> {
    // 1. TCP h2c + short < 24-byte HTTP/1.0 request on the same listener.
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra("[http.http2]\nh2c = true\n")
        .spawn();
    let (mut client, driver) = connect_h2c_tcp(srv.addr).await?;
    let resp = h2_get(&mut client, "http://localhost/inspect").await?;
    assert_eq!(resp.status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&resp.body)?;
    assert_eq!(json["protocol"], "HTTP/2");
    drop(client);
    driver.abort();
    let _ = driver.await;

    let mut raw = TcpStream::connect(srv.addr).await?;
    raw.write_all(b"GET /fast HTTP/1.0\r\n\r\n").await?;
    let mut out = String::new();
    tokio::time::timeout(IO_TIMEOUT, raw.read_to_string(&mut out)).await??;
    ensure!(
        out.contains("200 OK") && out.ends_with("fast"),
        "got: {out:?}"
    );
    let _ = stop(srv).await;

    // 2. Unix socket h2c.
    let sock_dir = std::env::temp_dir().join(format!("rapira-h2c-unix-{}", std::process::id()));
    std::fs::create_dir_all(&sock_dir)?;
    let sock_path = sock_dir.join("http.sock");
    let srv_unix = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_listen(ListenAddr::Unix(sock_path.clone()))
        .http_extra("[http.http2]\nh2c = true\n")
        .spawn();
    let unix = tokio::time::timeout(IO_TIMEOUT, UnixStream::connect(&sock_path)).await??;
    let (mut uclient, uconn) = h2::client::handshake(unix).await?;
    let udriver = tokio::spawn(async move {
        let _ = uconn.await;
    });
    let uresp = h2_get(&mut uclient, "http://localhost/inspect").await?;
    assert_eq!(uresp.status, StatusCode::OK);
    let ujson: Value = serde_json::from_slice(&uresp.body)?;
    assert_eq!(ujson["protocol"], "HTTP/2");
    drop(uclient);
    udriver.abort();
    let _ = udriver.await;
    let _ = stop(srv_unix).await;
    let _ = std::fs::remove_dir_all(&sock_dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_multiplexing_hints_trailers_and_validation() -> Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .workers(1)
        .http_extra(
            "middleware = [\"compress\"]\nmax_body_size_mb = 1\n[http.compress]\nmin_size = 64\n[http.http2]\nh2c = true\nheader_list_limit_bytes = 512\n",
        )
        .spawn();
    let (mut client, driver) = connect_h2c_tcp(srv.addr).await?;

    // Multiplexing: /delay-slow stays held while /fast completes, then /release-slow unblocks it.
    let (slow_fut, _) =
        client.send_request(Request::get("http://localhost/delay-slow").body(())?, true)?;
    let (fast_fut, _) =
        client.send_request(Request::get("http://localhost/fast").body(())?, true)?;
    let mut slow_task = std::pin::pin!(read_h2_response(slow_fut));
    let mut fast_task = std::pin::pin!(read_h2_response(fast_fut));
    let fast_resp = tokio::select! {
        r = &mut slow_task => anyhow::bail!("slow completed before fast: {:?}", r?.status),
        r = &mut fast_task => r?,
    };
    assert_eq!(fast_resp.status, StatusCode::OK);
    assert_eq!(fast_resp.body, b"fast");
    let release_resp = h2_get(&mut client, "http://localhost/release-slow").await?;
    assert_eq!(release_resp.status, StatusCode::OK);
    assert_eq!(release_resp.body, b"released");
    let slow_resp = slow_task.await?;
    assert_eq!(slow_resp.status, StatusCode::OK);
    assert_eq!(slow_resp.body, b"slow");

    // Multiple 103 Early Hints delivered strictly before final 200.
    let hints = h2_get(&mut client, "http://localhost/hints").await?;
    assert_eq!(hints.status, StatusCode::OK);
    assert_eq!(hints.body, b"hints-ok");
    assert_eq!(hints.informational.len(), 2);
    assert_eq!(hints.informational[0].status(), StatusCode::EARLY_HINTS);
    assert_eq!(
        hints.informational[0]
            .headers()
            .get(LINK)
            .and_then(|v| v.to_str().ok()),
        Some("</a.css>; rel=preload; as=style")
    );
    assert_eq!(
        hints.informational[1]
            .headers()
            .get(LINK)
            .and_then(|v| v.to_str().ok()),
        Some("</b.js>; rel=preload; as=script")
    );

    // HTTP/1.1 drops 103 cleanly on the same listener.
    let mut h1 = TcpStream::connect(srv.addr).await?;
    h1.write_all(b"GET /hints HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut h1_out = String::new();
    tokio::time::timeout(IO_TIMEOUT, h1.read_to_string(&mut h1_out)).await??;
    ensure!(!h1_out.contains("103 "), "h1 must drop 103: {h1_out:?}");
    ensure!(h1_out.starts_with("HTTP/1.1 200 OK") && h1_out.ends_with("hints-ok"));

    // Streamed body + trailers (preserves Trailer header).
    let ts = h2_get(&mut client, "http://localhost/trailers-stream").await?;
    assert_eq!(ts.status, StatusCode::OK);
    assert_eq!(ts.body, b"part1-part2");
    assert_eq!(
        ts.headers.get("trailer").and_then(|v| v.to_str().ok()),
        Some("x-digest")
    );
    assert_eq!(
        ts.trailers
            .as_ref()
            .and_then(|m| m.get("x-digest"))
            .and_then(|v| v.to_str().ok()),
        Some("sha256-ok")
    );

    // Trailers-only response.
    let to = h2_get(&mut client, "http://localhost/trailers-only").await?;
    assert_eq!(to.status, StatusCode::OK);
    assert!(to.body.is_empty());
    assert_eq!(
        to.trailers
            .as_ref()
            .and_then(|m| m.get("x-only"))
            .and_then(|v| v.to_str().ok()),
        Some("yes")
    );

    // Compressed body + trailers.
    let comp_req = Request::builder()
        .method(Method::GET)
        .uri("http://localhost/trailers-compressed")
        .header(ACCEPT_ENCODING, "gzip")
        .body(())?;
    let (comp_fut, _) = client.send_request(comp_req, true)?;
    let comp = read_h2_response(comp_fut).await?;
    assert_eq!(comp.status, StatusCode::OK);
    assert!(comp.headers.contains_key(CONTENT_ENCODING));
    assert_eq!(
        comp.trailers
            .as_ref()
            .and_then(|m| m.get("x-comp"))
            .and_then(|v| v.to_str().ok()),
        Some("done")
    );

    // Bodiless 204 and HEAD drop trailers.
    let r204 = h2_get(&mut client, "http://localhost/trailers-204").await?;
    assert_eq!(r204.status, StatusCode::NO_CONTENT);
    assert!(r204.trailers.is_none());
    let head_req = Request::builder()
        .method(Method::HEAD)
        .uri("http://localhost/trailers-head")
        .body(())?;
    let (head_fut, _) = client.send_request(head_req, true)?;
    let rhead = read_h2_response(head_fut).await?;
    assert_eq!(rhead.status, StatusCode::OK);
    assert!(rhead.trailers.is_none());

    // :authority + matching Host succeeds; mismatching Host returns 400 without Connection.
    let ok_host = Request::builder()
        .method(Method::GET)
        .uri("http://localhost:80/inspect")
        .header(HOST, "localhost:80")
        .body(())?;
    let (ok_fut, _) = client.send_request(ok_host, true)?;
    assert_eq!(read_h2_response(ok_fut).await?.status, StatusCode::OK);

    let bad_host = Request::builder()
        .method(Method::GET)
        .uri("http://localhost:80/inspect")
        .header(HOST, "evil.example:80")
        .body(())?;
    let (bad_fut, _) = client.send_request(bad_host, true)?;
    let bad = read_h2_response(bad_fut).await?;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert!(!bad.headers.contains_key("connection"));

    // 101 returns 502 without Connection header.
    let r101 = h2_get(&mut client, "http://localhost/status-101").await?;
    assert_eq!(r101.status, StatusCode::BAD_GATEWAY);
    assert!(!r101.headers.contains_key("connection"));

    // > 64 KiB POST body flow control.
    let big = vec![b'b'; 96 << 10];
    let up_req = Request::builder()
        .method(Method::POST)
        .uri("http://localhost/inspect")
        .body(())?;
    let (up_fut, mut up_send) = client.send_request(up_req, false)?;
    let mut rem = Bytes::from(big.clone());
    while !rem.is_empty() {
        up_send.reserve_capacity(rem.len());
        let avail = std::future::poll_fn(|cx| up_send.poll_capacity(cx))
            .await
            .context("capacity closed")??;
        let part = rem.split_to(avail.min(rem.len()));
        up_send.send_data(part, rem.is_empty())?;
    }
    let up = read_h2_response(up_fut).await?;
    assert_eq!(up.status, StatusCode::OK);
    let up_json: Value = serde_json::from_slice(&up.body)?;
    assert_eq!(up_json["body_len"], big.len());

    // Concurrent multipart uploads exceeding the 2 MiB per-connection cap (max_body_size_mb = 1)
    // must succeed once spooled file bytes release back to the connection and pool budgets.
    async fn send_h2_bytes(
        send: &mut h2::SendStream<Bytes>,
        mut rem: Bytes,
        eos: bool,
    ) -> Result<()> {
        while !rem.is_empty() {
            send.reserve_capacity(rem.len());
            let avail = std::future::poll_fn(|cx| send.poll_capacity(cx))
                .await
                .context("capacity closed")??;
            let part = rem.split_to(avail.min(rem.len()));
            send.send_data(part, eos && rem.is_empty())?;
        }
        Ok(())
    }
    let mp_head = b"--b123\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n";
    let mut first_part = Vec::with_capacity(mp_head.len() + (700 << 10));
    first_part.extend_from_slice(mp_head);
    first_part.extend(std::iter::repeat_n(b'u', 700 << 10));
    let first_part = Bytes::from(first_part);
    let mp_tail = b"\r\n--b123--\r\n";
    let mut last_part = Vec::with_capacity((150 << 10) + mp_tail.len());
    last_part.extend(std::iter::repeat_n(b'v', 150 << 10));
    last_part.extend_from_slice(mp_tail);
    let last_part = Bytes::from(last_part);
    let mut uploads = Vec::with_capacity(3);
    for _ in 0..3 {
        let req = Request::builder()
            .method(Method::POST)
            .uri("http://localhost/upload-size")
            .header(CONTENT_TYPE, "multipart/form-data; boundary=b123")
            .body(())?;
        let (fut, mut send) = client.send_request(req, false)?;
        send_h2_bytes(&mut send, first_part.clone(), false).await?;
        uploads.push((fut, send));
    }
    for (fut, mut send) in uploads {
        send_h2_bytes(&mut send, last_part.clone(), true).await?;
        let resp = read_h2_response(fut).await?;
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.body, b"870400");
    }

    // Expect: 100-continue sends 100 Continue on a valid POST and skips it on 413.
    let exp_ok = Request::builder()
        .method(Method::POST)
        .uri("http://localhost/inspect")
        .header(EXPECT, "100-continue")
        .header(CONTENT_LENGTH, "4")
        .body(())?;
    let (mut exp_ok_fut, mut exp_ok_send) = client.send_request(exp_ok, false)?;
    let info = tokio::time::timeout(
        IO_TIMEOUT,
        std::future::poll_fn(|cx| exp_ok_fut.poll_informational(cx)),
    )
    .await?
    .context("expected 100 Continue")??;
    assert_eq!(info.status(), StatusCode::CONTINUE);
    exp_ok_send.send_data(Bytes::from_static(b"test"), true)?;
    let exp_ok_resp = read_h2_response(exp_ok_fut).await?;
    assert_eq!(exp_ok_resp.status, StatusCode::OK);

    let exp_413 = Request::builder()
        .method(Method::POST)
        .uri("http://localhost/inspect")
        .header(EXPECT, "100-continue")
        .header(CONTENT_LENGTH, "2097152")
        .body(())?;
    let (exp_413_fut, _) = client.send_request(exp_413, false)?;
    let exp_413_resp = read_h2_response(exp_413_fut).await?;
    assert_eq!(exp_413_resp.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(exp_413_resp.informational.is_empty());

    // Oversized header list rejected with 431 (or stream reset).
    let huge_val = "x".repeat(1024);
    let big_hdr = Request::builder()
        .method(Method::GET)
        .uri("http://localhost/fast")
        .header("x-big", huge_val)
        .body(())?;
    let (big_hdr_fut, _) = client.send_request(big_hdr, true)?;
    match read_h2_response(big_hdr_fut).await {
        Ok(r) => assert_eq!(r.status, StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE),
        Err(e) => ensure!(
            e.downcast_ref::<h2::Error>()
                .and_then(h2::Error::reason)
                .is_some(),
            "unexpected header-limit error: {e:#}"
        ),
    }

    drop(client);
    driver.abort();
    let _ = driver.await;
    let _ = stop(srv).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_stream_abort_isolation_and_client_cancel() -> Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .workers(1)
        .http_extra("[http.http2]\nh2c = true\n")
        .spawn();
    let (mut client, driver) = connect_h2c_tcp(srv.addr).await?;

    // Aborted stream resets only itself; sibling stream completes 200.
    let (abort_fut, _) = client.send_request(
        Request::get("http://localhost/abort-stream").body(())?,
        true,
    )?;
    let abort_err = read_h2_response(abort_fut)
        .await
        .err()
        .context("expected stream reset on /abort-stream")?;
    let h2_err = abort_err
        .downcast_ref::<h2::Error>()
        .context("expected h2::Error")?;
    assert_eq!(h2_err.reason(), Some(Reason::INTERNAL_ERROR));

    let sib = h2_get(&mut client, "http://localhost/fast").await?;
    assert_eq!(sib.status, StatusCode::OK);
    assert_eq!(sib.body, b"fast");

    // Client RST_STREAM(CANCEL) sets $exchange->isCancelled() === true.
    let (mut cancel_fut, mut cancel_send) =
        client.send_request(Request::get("http://localhost/cancel-wait").body(())?, true)?;
    let ready = tokio::time::timeout(
        IO_TIMEOUT,
        std::future::poll_fn(|cx| cancel_fut.poll_informational(cx)),
    )
    .await?
    .context("expected 103 readiness hint from /cancel-wait")??;
    assert_eq!(ready.status(), StatusCode::EARLY_HINTS);
    assert_eq!(
        ready.headers().get("x-ready").and_then(|v| v.to_str().ok()),
        Some("1")
    );
    cancel_send.send_reset(Reason::CANCEL);
    drop(cancel_fut);
    drop(cancel_send);
    let mut observed = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let check = h2_get(&mut client, "http://localhost/last-cancelled").await?;
        let json: Value = serde_json::from_slice(&check.body)?;
        if json["cancelled"] == true {
            observed = true;
            break;
        }
    }
    ensure!(
        observed,
        "expected /cancel-wait to observe isCancelled() === true"
    );

    drop(client);
    driver.abort();
    let _ = driver.await;
    let _ = stop(srv).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_graceful_drain_finishes_in_flight_stream() -> Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .json_log()
        .http_extra("[http.http2]\nh2c = true\n")
        .spawn();
    let (mut client, driver) = connect_h2c_tcp(srv.addr).await?;
    let (fut, _) =
        client.send_request(Request::get("http://localhost/drain-slow").body(())?, true)?;
    let resp = tokio::time::timeout(IO_TIMEOUT, fut).await??;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut recv = resp.into_body();
    let first = tokio::time::timeout(IO_TIMEOUT, recv.data())
        .await?
        .context("expected initial chunk from /drain-slow")??;
    recv.flow_control().release_capacity(first.len())?;
    let mut body = first.to_vec();
    ensure!(body == b"start-", "unexpected initial chunk: {body:?}");
    let stop_task = tokio::spawn(stop(srv));
    while let Some(chunk) = tokio::time::timeout(IO_TIMEOUT, recv.data()).await? {
        let chunk = chunk?;
        recv.flow_control().release_capacity(chunk.len())?;
        body.extend_from_slice(&chunk);
    }
    assert_eq!(body, b"start-done");
    drop(client);
    driver.abort();
    let _ = driver.await;
    let srv = stop_task.await?;
    let has_error = tests::server_log::records(&srv.log_file())
        .iter()
        .any(|r| r.level == tracing::Level::ERROR);
    let log = std::fs::read_to_string(srv.log_file()).unwrap_or_default();
    ensure!(!has_error, "unexpected ERROR log during h2 drain: {log}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_keepalive_ping_timeout_closes_unresponsive_peer() -> Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(
            "[http.http2]\nh2c = true\nkeepalive_interval_secs = 1\nkeepalive_timeout_secs = 1\n",
        )
        .spawn();
    let started = tokio::time::Instant::now();
    let mut tcp = TcpStream::connect(srv.addr).await?;
    tcp.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await?;
    tcp.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await?;
    let mut buf = [0u8; 256];
    let mut received = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            match tcp.read(&mut buf).await {
                Ok(0) => return true,
                Ok(n) => received.extend_from_slice(&buf[..n]),
                Err(_) => return true,
            }
        }
    })
    .await
    .unwrap_or(false);
    let elapsed = started.elapsed();
    ensure!(
        closed,
        "unresponsive HTTP/2 peer must be closed after keepalive timeout"
    );
    ensure!(
        elapsed >= Duration::from_millis(1800),
        "server closed too early after {elapsed:?}"
    );
    let mut saw_settings = false;
    let mut saw_ping = false;
    let mut saw_goaway = false;
    let mut pos = 0usize;
    while pos + 9 <= received.len() {
        let len = ((received[pos] as usize) << 16)
            | ((received[pos + 1] as usize) << 8)
            | (received[pos + 2] as usize);
        let frame_type = received[pos + 3];
        let flags = received[pos + 4];
        if pos + 9 + len > received.len() {
            break;
        }
        match frame_type {
            0x04 => saw_settings = true,
            0x06 if flags == 0x00 && len == 8 => saw_ping = true,
            0x07 => saw_goaway = true,
            _ => {}
        }
        pos += 9 + len;
    }
    ensure!(saw_settings, "missing server SETTINGS frame: {received:?}");
    ensure!(
        saw_ping,
        "missing server keepalive PING frame: {received:?}"
    );
    ensure!(saw_goaway, "missing server GOAWAY frame: {received:?}");
    let _ = stop(srv).await;
    Ok(())
}

#[test]
fn http2_boot_failures_reject_invalid_configs() {
    let certs = CertDir::create();
    let cases = [
        (
            "http2 without tls or h2c",
            "[http.http2]\n".to_owned(),
            "[http.http2] requires [http.tls] or http.http2.h2c = true",
        ),
        (
            "http2 h2c with tls",
            certs.tls_extra("[http.http2]\nh2c = true\n"),
            "http.http2.h2c cannot be enabled together with [http.tls]",
        ),
    ];
    for (name, extra, needle) in cases {
        let err = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
            .http_extra(&extra)
            .boot_failure();
        assert!(!err.status.success(), "{name}: {}", err.log);
        assert!(err.log.contains(needle), "{name}: log={}", err.log);
    }
}
