//! End-to-end HTTP/3 tests over real QUIC (`quinn` + `h3-quinn` + `h3::client`).

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use bytes::{Buf, Bytes};
use h3::error::Code;
use http::header::{ALT_SVC, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, EXPECT, HOST, LINK};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use opentelemetry_proto::tonic::common::v1::any_value::Value as ProtoValue;
use quinn::crypto::rustls::QuicClientConfig;
use rapira_config::Mode;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SerialNumber};
use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tests::{fixture, poll};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;

use crate::harness::{BOOT, Server, Spawn, stop};
use crate::otel_collector::{CollectorProto, MockCollector, attrs_map, find_span, wait_spans};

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
        let path = std::env::temp_dir().join(format!("rapira-h3-e2e-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create cert temp dir");

        let mut ca_params = CertificateParams::new(Vec::new()).expect("CA params");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "Rapira H3 E2E CA");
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
            .push(DnType::OrganizationName, "Rapira H3 Org");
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

    fn tls_extra(&self, extra: &str) -> String {
        format!(
            "[http.tls]\ncert = {:?}\nkey = {:?}\n{extra}",
            self.server_cert, self.server_key
        )
    }

    fn mtls_extra(&self, extra: &str) -> String {
        format!(
            "[http.tls]\ncert = {:?}\nkey = {:?}\nclient_ca = {:?}\nclient_auth = \"required\"\nmin_version = \"1.2\"\n{extra}",
            self.server_cert, self.server_key, self.client_ca
        )
    }

    fn rustls_client_config(&self, alpn: &[&[u8]], with_client_cert: bool) -> rustls::ClientConfig {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut roots = RootCertStore::empty();
        for item in CertificateDer::pem_slice_iter(&self.ca_pem) {
            roots.add(item.expect("ca cert")).expect("add ca");
        }
        let builder = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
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
        cfg
    }
}

fn logged_h3_udp_addr(srv: &Server) -> SocketAddr {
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

struct H3Client {
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    send_request: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    driver: JoinHandle<()>,
}

impl H3Client {
    async fn connect(addr: SocketAddr, certs: &CertDir, with_client_cert: bool) -> Result<Self> {
        let tls_cfg = certs.rustls_client_config(&[b"h3"], with_client_cert);
        let crypto = QuicClientConfig::try_from(tls_cfg)?;
        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
        endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        let conn = tokio::time::timeout(IO_TIMEOUT, endpoint.connect(addr, "localhost")?).await??;
        let (mut driver, send_request) = tokio::time::timeout(
            IO_TIMEOUT,
            h3::client::new(h3_quinn::Connection::new(conn.clone())),
        )
        .await??;
        let driver = tokio::spawn(async move {
            let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
        });
        Ok(Self {
            endpoint,
            conn,
            send_request,
            driver,
        })
    }

    async fn close(self) {
        self.conn.close(quinn::VarInt::from_u32(0), b"done");
        self.driver.abort();
        let _ = self.driver.await;
        self.endpoint.wait_idle().await;
    }
}

struct H3Resp {
    informational: Vec<Response<()>>,
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
    trailers: Option<HeaderMap>,
}

async fn read_h3_response<S>(stream: &mut h3::client::RequestStream<S, Bytes>) -> Result<H3Resp>
where
    S: h3::quic::RecvStream,
{
    let mut informational = Vec::new();
    let resp = loop {
        let next = tokio::time::timeout(IO_TIMEOUT, stream.recv_response()).await??;
        if next.status().is_informational() {
            informational.push(next);
            continue;
        }
        break next;
    };
    let status = resp.status();
    let headers = resp.headers().clone();
    let mut body = Vec::new();
    while let Some(mut chunk) = tokio::time::timeout(IO_TIMEOUT, stream.recv_data()).await?? {
        body.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
    }
    let trailers = tokio::time::timeout(IO_TIMEOUT, stream.recv_trailers()).await??;
    Ok(H3Resp {
        informational,
        status,
        headers,
        body,
        trailers,
    })
}

async fn h3_get(client: &mut H3Client, uri: &str) -> Result<H3Resp> {
    let req = Request::builder().method(Method::GET).uri(uri).body(())?;
    let mut stream =
        tokio::time::timeout(IO_TIMEOUT, client.send_request.send_request(req)).await??;
    stream.finish().await?;
    read_h3_response(&mut stream).await
}

async fn h1_tls_get(
    addr: SocketAddr,
    certs: &CertDir,
    with_client_cert: bool,
    path: &str,
) -> Result<(StatusCode, HeaderMap)> {
    let tcp = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(addr)).await??;
    let connector = TlsConnector::from(Arc::new(
        certs.rustls_client_config(&[b"http/1.1"], with_client_cert),
    ));
    let tls = tokio::time::timeout(
        IO_TIMEOUT,
        connector.connect(ServerName::try_from("localhost")?, tcp),
    )
    .await??;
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
    let headers = resp.headers().clone();
    let _ = resp.into_body().collect().await?;
    drop(send);
    driver.abort();
    let _ = driver.await;
    Ok((status, headers))
}

async fn h2_tls_get(
    addr: SocketAddr,
    certs: &CertDir,
    with_client_cert: bool,
    path: &str,
) -> Result<(StatusCode, HeaderMap)> {
    let tcp = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(addr)).await??;
    let connector = TlsConnector::from(Arc::new(
        certs.rustls_client_config(&[b"h2"], with_client_cert),
    ));
    let tls = tokio::time::timeout(
        IO_TIMEOUT,
        connector.connect(ServerName::try_from("localhost")?, tcp),
    )
    .await??;
    let (mut client, conn) = tokio::time::timeout(IO_TIMEOUT, h2::client::handshake(tls)).await??;
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("https://localhost{path}"))
        .body(())?;
    let (fut, _) = client.send_request(req, true)?;
    let resp = tokio::time::timeout(IO_TIMEOUT, fut).await??;
    let status = resp.status();
    let headers = resp.headers().clone();
    let mut recv = resp.into_body();
    while let Some(chunk) = tokio::time::timeout(IO_TIMEOUT, recv.data()).await? {
        let chunk = chunk?;
        recv.flow_control().release_capacity(chunk.len())?;
    }
    drop(client);
    driver.abort();
    let _ = driver.await;
    Ok((status, headers))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_tls13_mtls_nullable_cipher_and_alt_svc() -> Result<()> {
    let certs = CertDir::create();

    // 1. Default UDP port matches TCP port; min_version = "1.2" still forces TLS 1.3 on QUIC.
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(&certs.mtls_extra("[http.http2]\n[http.http3]\n"))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);
    assert_eq!(udp_addr.port(), srv.addr.port());

    let mut client = H3Client::connect(udp_addr, &certs, true).await?;
    let resp = h3_get(&mut client, "https://localhost/inspect?a=1").await?;
    assert_eq!(resp.status, StatusCode::OK);
    assert!(!resp.headers.contains_key(ALT_SVC));
    let json: Value = serde_json::from_slice(&resp.body)?;
    assert_eq!(json["protocol"], "HTTP/3");
    assert_eq!(json["target"], "/inspect?a=1");
    assert_eq!(json["authority"], "localhost");
    assert_eq!(json["tls"]["version"], "TLSv1.3");
    assert!(json["tls"]["cipher"].is_null(), "tls={}", json["tls"]);
    assert_eq!(json["tls"]["negotiatedProtocol"], "h3");
    assert_eq!(json["tls"]["requestedServerName"], "localhost");
    assert_eq!(json["tls"]["certSerial"], "7b10");
    assert_eq!(json["tls"]["certOrganization"], "Rapira H3 Org");
    assert_eq!(json["tls"]["certFingerprint"], certs.client_fingerprint);
    client.close().await;

    let want_alt = format!("h3=\":{}\"; ma=86400", udp_addr.port());
    let (h1_status, h1_hdrs) = h1_tls_get(srv.addr, &certs, true, "/inspect").await?;
    assert_eq!(h1_status, StatusCode::OK);
    assert_eq!(
        h1_hdrs.get(ALT_SVC).and_then(|v| v.to_str().ok()),
        Some(want_alt.as_str())
    );

    let (h2_status, h2_hdrs) = h2_tls_get(srv.addr, &certs, true, "/inspect").await?;
    assert_eq!(h2_status, StatusCode::OK);
    assert_eq!(
        h2_hdrs.get(ALT_SVC).and_then(|v| v.to_str().ok()),
        Some(want_alt.as_str())
    );

    let (custom_h1_status, custom_h1_hdrs) =
        h1_tls_get(srv.addr, &certs, true, "/custom-alt-svc").await?;
    assert_eq!(custom_h1_status, StatusCode::OK);
    assert_eq!(
        custom_h1_hdrs.get(ALT_SVC).and_then(|v| v.to_str().ok()),
        Some("h3=\":9443\"; ma=60")
    );
    let (custom_h2_status, custom_h2_hdrs) =
        h2_tls_get(srv.addr, &certs, true, "/custom-alt-svc").await?;
    assert_eq!(custom_h2_status, StatusCode::OK);
    assert_eq!(
        custom_h2_hdrs.get(ALT_SVC).and_then(|v| v.to_str().ok()),
        Some("h3=\":9443\"; ma=60")
    );
    let _ = stop(srv).await;

    // 2. Separate UDP listen override + alt_svc_port + alt_svc_max_age_secs.
    let tcp_port = crate::harness::free_port();
    let mut udp_port = crate::harness::free_port();
    while udp_port == tcp_port {
        udp_port = crate::harness::free_port();
    }
    let srv_override = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_listen(rapira_net::ListenAddr::Tcp(([127, 0, 0, 1], tcp_port).into()))
        .http_extra(&certs.tls_extra(&format!(
            "[http.http2]\n[http.http3]\nlisten = \"127.0.0.1:{udp_port}\"\nalt_svc_port = 443\nalt_svc_max_age_secs = 3600\n"
        )))
        .spawn();
    let override_udp = logged_h3_udp_addr(&srv_override);
    assert_eq!(srv_override.addr.port(), tcp_port);
    assert_eq!(override_udp.port(), udp_port);
    let mut c2 = H3Client::connect(override_udp, &certs, false).await?;
    let r2 = h3_get(&mut c2, "https://localhost/fast").await?;
    assert_eq!(r2.status, StatusCode::OK);
    assert_eq!(r2.body, b"fast");
    c2.close().await;
    let (_, ov_hdrs) = h1_tls_get(srv_override.addr, &certs, false, "/fast").await?;
    assert_eq!(
        ov_hdrs.get(ALT_SVC).and_then(|v| v.to_str().ok()),
        Some("h3=\":443\"; ma=3600")
    );
    let _ = stop(srv_override).await;

    // 3. alt_svc_max_age_secs = 0 suppresses Alt-Svc on HTTPS HTTP/1.1 and HTTP/2.
    let srv_no_alt = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(&certs.tls_extra("[http.http2]\n[http.http3]\nalt_svc_max_age_secs = 0\n"))
        .spawn();
    let (_, no_alt_h1) = h1_tls_get(srv_no_alt.addr, &certs, false, "/fast").await?;
    let (_, no_alt_h2) = h2_tls_get(srv_no_alt.addr, &certs, false, "/fast").await?;
    assert!(!no_alt_h1.contains_key(ALT_SVC));
    assert!(!no_alt_h2.contains_key(ALT_SVC));
    let _ = stop(srv_no_alt).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_worker_mode_sets_cgi_protocol_host_and_https() -> Result<()> {
    let certs = CertDir::create();
    let srv = Spawn::http(Mode::Worker, fixture("http2/worker.php"))
        .http_extra(&certs.tls_extra("[http.http3]\n"))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);
    let mut client = H3Client::connect(udp_addr, &certs, false).await?;

    let resp = h3_get(&mut client, "https://example.local:9443/worker-path?x=3").await?;
    assert_eq!(resp.status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&resp.body)?;
    assert_eq!(json["protocol"], "HTTP/3.0");
    assert_eq!(json["host"], "example.local:9443");
    assert_eq!(json["https"], "on");
    assert_eq!(json["scheme"], "https");
    assert_eq!(json["uri"], "/worker-path?x=3");

    client.close().await;
    let _ = stop(srv).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_multiplexing_hints_trailers_continue_and_limits() -> Result<()> {
    let certs = CertDir::create();
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .workers(1)
        .http_extra(&format!(
            "middleware = [\"compress\"]\nmax_body_size_mb = 1\n{}",
            certs.tls_extra(
                "[http.compress]\nmin_size = 64\n[http.http3]\nheader_list_limit_bytes = 512\n",
            )
        ))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);
    let mut client = H3Client::connect(udp_addr, &certs, false).await?;

    // Multiplexing: /delay-slow stays held while /fast finishes, then /release-slow unblocks it.
    let mut slow_stream = client
        .send_request
        .send_request(Request::get("https://localhost/delay-slow").body(())?)
        .await?;
    slow_stream.finish().await?;
    let mut fast_stream = client
        .send_request
        .send_request(Request::get("https://localhost/fast").body(())?)
        .await?;
    fast_stream.finish().await?;
    let mut slow_fut = std::pin::pin!(read_h3_response(&mut slow_stream));
    let mut fast_fut = std::pin::pin!(read_h3_response(&mut fast_stream));
    let fast_resp = tokio::select! {
        r = &mut slow_fut => anyhow::bail!("slow completed before fast: {:?}", r?.status),
        r = &mut fast_fut => r?,
    };
    assert_eq!(fast_resp.status, StatusCode::OK);
    assert_eq!(fast_resp.body, b"fast");
    let release_resp = h3_get(&mut client, "https://localhost/release-slow").await?;
    assert_eq!(release_resp.status, StatusCode::OK);
    let slow_resp = slow_fut.await?;
    assert_eq!(slow_resp.status, StatusCode::OK);
    assert_eq!(slow_resp.body, b"slow");

    // 103 Early Hints delivered in order before 200.
    let hints = h3_get(&mut client, "https://localhost/hints").await?;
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
    assert_eq!(hints.informational[1].status(), StatusCode::EARLY_HINTS);
    assert_eq!(
        hints.informational[1]
            .headers()
            .get(LINK)
            .and_then(|v| v.to_str().ok()),
        Some("</b.js>; rel=preload; as=script")
    );

    // Trailers (streamed, trailers-only, compressed, and dropped on 204 / HEAD).
    let ts = h3_get(&mut client, "https://localhost/trailers-stream").await?;
    assert_eq!(ts.status, StatusCode::OK);
    assert_eq!(ts.body, b"part1-part2");
    assert_eq!(
        ts.trailers
            .as_ref()
            .and_then(|t| t.get("x-digest"))
            .and_then(|v| v.to_str().ok()),
        Some("sha256-ok")
    );

    let to = h3_get(&mut client, "https://localhost/trailers-only").await?;
    assert_eq!(to.status, StatusCode::OK);
    assert!(to.body.is_empty());
    assert_eq!(
        to.trailers
            .as_ref()
            .and_then(|t| t.get("x-only"))
            .and_then(|v| v.to_str().ok()),
        Some("yes")
    );

    let tc_req = Request::builder()
        .method(Method::GET)
        .uri("https://localhost/trailers-compressed")
        .header("accept-encoding", "gzip")
        .body(())?;
    let mut tc_stream = client.send_request.send_request(tc_req).await?;
    tc_stream.finish().await?;
    let tc = read_h3_response(&mut tc_stream).await?;
    assert_eq!(tc.status, StatusCode::OK);
    assert_eq!(
        tc.headers
            .get(CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    assert_eq!(
        tc.trailers
            .as_ref()
            .and_then(|t| t.get("x-comp"))
            .and_then(|v| v.to_str().ok()),
        Some("done")
    );

    let t204 = h3_get(&mut client, "https://localhost/trailers-204").await?;
    assert_eq!(t204.status, StatusCode::NO_CONTENT);
    assert!(t204.trailers.is_none());

    let mut head_stream = client
        .send_request
        .send_request(Request::head("https://localhost/trailers-head").body(())?)
        .await?;
    head_stream.finish().await?;
    let thead = read_h3_response(&mut head_stream).await?;
    assert_eq!(thead.status, StatusCode::OK);
    assert!(thead.trailers.is_none());

    // 101 normalizes to 502 without Connection: close.
    let s101 = h3_get(&mut client, "https://localhost/status-101").await?;
    assert_eq!(s101.status, StatusCode::BAD_GATEWAY);
    assert!(!s101.headers.contains_key(http::header::CONNECTION));

    // Expect: 100-continue sends 100 before reading the body and skips it on 413.
    let cont_req = Request::builder()
        .method(Method::POST)
        .uri("https://localhost/inspect")
        .header(EXPECT, "100-continue")
        .header(CONTENT_LENGTH, "5")
        .body(())?;
    let mut cont_stream = client.send_request.send_request(cont_req).await?;
    let cont_head = tokio::time::timeout(IO_TIMEOUT, cont_stream.recv_response()).await??;
    assert_eq!(cont_head.status(), StatusCode::CONTINUE);
    cont_stream.send_data(Bytes::from_static(b"hello")).await?;
    cont_stream.finish().await?;
    let cont_resp = read_h3_response(&mut cont_stream).await?;
    assert_eq!(cont_resp.status, StatusCode::OK);
    let cont_json: Value = serde_json::from_slice(&cont_resp.body)?;
    assert_eq!(cont_json["body_len"], 5);

    let big_req = Request::builder()
        .method(Method::POST)
        .uri("https://localhost/inspect")
        .header(EXPECT, "100-continue")
        .header(CONTENT_LENGTH, (2 * 1024 * 1024).to_string())
        .body(())?;
    let mut big_stream = client.send_request.send_request(big_req).await?;
    let big_resp = tokio::time::timeout(IO_TIMEOUT, big_stream.recv_response()).await??;
    assert_eq!(big_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Oversized header list is rejected locally once SETTINGS arrive, and answered 431 before SETTINGS arrive.
    let big_hdr_req = Request::builder()
        .method(Method::GET)
        .uri("https://localhost/fast")
        .header("x-big", "a".repeat(1024))
        .body(())?;
    let local_err = match client.send_request.send_request(big_hdr_req).await {
        Ok(_) => panic!("expected local HeaderTooBig after server SETTINGS"),
        Err(err) => err,
    };
    assert!(
        matches!(
            local_err,
            h3::error::StreamError::HeaderTooBig { max_size: 512, .. }
        ),
        "unexpected error: {local_err:?}"
    );

    let tls_cfg = certs.rustls_client_config(&[b"h3"], false);
    let crypto = QuicClientConfig::try_from(tls_cfg)?;
    let mut raw_ep = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
    raw_ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let raw_conn =
        tokio::time::timeout(IO_TIMEOUT, raw_ep.connect(udp_addr, "localhost")?).await??;
    let (mut raw_driver, mut raw_send) = tokio::time::timeout(
        IO_TIMEOUT,
        h3::client::new(h3_quinn::Connection::new(raw_conn.clone())),
    )
    .await??;
    // Send before polling raw_driver so client does not yet hold server SETTINGS_MAX_FIELD_SECTION_SIZE.
    let pre_settings_req = Request::builder()
        .method(Method::GET)
        .uri("https://localhost/fast")
        .header("x-big", "a".repeat(1024))
        .body(())?;
    let mut big_hdr_stream =
        tokio::time::timeout(IO_TIMEOUT, raw_send.send_request(pre_settings_req)).await??;
    // The server can reply 431 and drop the recv stream (STOP_SENDING 0x0) before finish() runs.
    let _ = big_hdr_stream.finish().await;
    let raw_driver_task = tokio::spawn(async move {
        let _ = std::future::poll_fn(|cx| raw_driver.poll_close(cx)).await;
    });
    let big_hdr_resp = read_h3_response(&mut big_hdr_stream).await?;
    assert_eq!(
        big_hdr_resp.status,
        StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE
    );
    raw_conn.close(quinn::VarInt::from_u32(0), b"done");
    raw_driver_task.abort();
    let _ = raw_driver_task.await;
    raw_ep.wait_idle().await;

    // Multipart upload succeeds over HTTP/3.
    let mp_body = concat!(
        "--h3bound\r\n",
        "Content-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n",
        "Content-Type: text/plain\r\n\r\n",
        "hello-h3!\r\n",
        "--h3bound--\r\n"
    );
    let mp_req = Request::builder()
        .method(Method::POST)
        .uri("https://localhost/upload-size")
        .header(CONTENT_TYPE, "multipart/form-data; boundary=h3bound")
        .body(())?;
    let mut mp_stream = client.send_request.send_request(mp_req).await?;
    mp_stream
        .send_data(Bytes::from_static(mp_body.as_bytes()))
        .await?;
    mp_stream.finish().await?;
    let mp_resp = read_h3_response(&mut mp_stream).await?;
    assert_eq!(mp_resp.status, StatusCode::OK);
    assert_eq!(mp_resp.body, b"9");

    client.close().await;
    let _ = stop(srv).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_abort_isolation_and_stop_sending_cancellation() -> Result<()> {
    let certs = CertDir::create();
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .workers(1)
        .http_extra(&certs.tls_extra("[http.http3]\n"))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);
    let mut client = H3Client::connect(udp_addr, &certs, false).await?;

    // Aborted stream resets only that stream; connection stays usable.
    let mut abort_stream = client
        .send_request
        .send_request(Request::get("https://localhost/abort-stream").body(())?)
        .await?;
    abort_stream.finish().await?;
    let abort_res = read_h3_response(&mut abort_stream).await;
    let abort_err = match abort_res {
        Ok(_) => anyhow::bail!("expected aborted stream error"),
        Err(err) => err,
    };
    let is_internal_err = matches!(
        abort_err.downcast_ref::<h3::error::StreamError>(),
        Some(
            h3::error::StreamError::RemoteTerminate {
                code: Code::H3_INTERNAL_ERROR,
                ..
            } | h3::error::StreamError::StreamError {
                code: Code::H3_INTERNAL_ERROR,
                ..
            }
        )
    );
    ensure!(
        is_internal_err,
        "expected H3_INTERNAL_ERROR on aborted stream, got: {abort_err:?}"
    );
    let after_abort = h3_get(&mut client, "https://localhost/fast").await?;
    assert_eq!(after_abort.status, StatusCode::OK);
    assert_eq!(after_abort.body, b"fast");

    // Client STOP_SENDING cancels only that exchange.
    let mut cancel_stream = client
        .send_request
        .send_request(Request::get("https://localhost/cancel-wait").body(())?)
        .await?;
    cancel_stream.finish().await?;
    let ready = tokio::time::timeout(IO_TIMEOUT, cancel_stream.recv_response()).await??;
    assert_eq!(ready.status(), StatusCode::EARLY_HINTS);
    cancel_stream.stop_sending(Code::H3_REQUEST_CANCELLED);
    drop(cancel_stream);

    let mut observed = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let check = h3_get(&mut client, "https://localhost/last-cancelled").await?;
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

    client.close().await;
    let _ = stop(srv).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_graceful_drain_finishes_in_flight_stream() -> Result<()> {
    let certs = CertDir::create();
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .json_log()
        .http_extra(&certs.tls_extra("[http.http3]\n"))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);
    let mut client = H3Client::connect(udp_addr, &certs, false).await?;

    let mut stream = client
        .send_request
        .send_request(Request::get("https://localhost/drain-slow").body(())?)
        .await?;
    stream.finish().await?;
    let resp = tokio::time::timeout(IO_TIMEOUT, stream.recv_response()).await??;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut first = tokio::time::timeout(IO_TIMEOUT, stream.recv_data())
        .await??
        .context("expected initial chunk from /drain-slow")?;
    let mut body = first.copy_to_bytes(first.remaining()).to_vec();
    ensure!(body == b"start-", "unexpected initial chunk: {body:?}");

    let stop_task = tokio::spawn(stop(srv));
    while let Some(mut chunk) = tokio::time::timeout(IO_TIMEOUT, stream.recv_data()).await?? {
        body.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
    }
    assert_eq!(body, b"start-done");
    client.close().await;
    let srv = stop_task.await?;
    let has_error = tests::server_log::records(&srv.log_file())
        .iter()
        .any(|r| r.level == tracing::Level::ERROR);
    let log = std::fs::read_to_string(srv.log_file()).unwrap_or_default();
    ensure!(!has_error, "unexpected ERROR log during h3 drain: {log}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_graceful_drain_rejects_unresolved_stream_without_stalling() -> Result<()> {
    let certs = CertDir::create();
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .json_log()
        .http_extra(&certs.tls_extra("[http.http3]\n"))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);
    let mut client = H3Client::connect(udp_addr, &certs, false).await?;

    // Open a raw QUIC bidi stream with an incomplete HEADERS frame type byte (0x01).
    let (mut raw_send, mut raw_recv) = client.conn.open_bi().await?;
    raw_send.write_all(&[0x01]).await?;
    // Ensure server accepts the unresolved stream before initiating drain.
    let ok = h3_get(&mut client, "https://localhost/fast").await?;
    assert_eq!(ok.status, StatusCode::OK);

    let stop_task = tokio::spawn(stop(srv));
    let mut buf = [0u8; 16];
    let read_res = tokio::time::timeout(Duration::from_secs(5), raw_recv.read(&mut buf)).await?;
    let reset_err = match read_res {
        Ok(other) => anyhow::bail!("expected H3_REQUEST_REJECTED reset, got Ok({other:?})"),
        Err(err) => err,
    };
    assert!(
        matches!(
            reset_err,
            quinn::ReadError::Reset(code) if code.into_inner() == Code::H3_REQUEST_REJECTED.value()
        ),
        "unexpected error on unresolved stream during drain: {reset_err:?}"
    );
    client.close().await;
    let srv = stop_task.await?;
    let has_error = tests::server_log::records(&srv.log_file())
        .iter()
        .any(|r| r.level == tracing::Level::ERROR);
    let log = std::fs::read_to_string(srv.log_file()).unwrap_or_default();
    ensure!(
        !has_error,
        "unexpected ERROR log during unresolved stream drain: {log}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_client_goaway_keeps_active_stream_alive() -> Result<()> {
    let certs = CertDir::create();
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .json_log()
        .http_extra(&certs.tls_extra("[http.http3]\n"))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);

    let tls_cfg = certs.rustls_client_config(&[b"h3"], false);
    let crypto = QuicClientConfig::try_from(tls_cfg)?;
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let conn = tokio::time::timeout(IO_TIMEOUT, endpoint.connect(udp_addr, "localhost")?).await??;
    let (mut driver, mut send_request) = tokio::time::timeout(
        IO_TIMEOUT,
        h3::client::new(h3_quinn::Connection::new(conn.clone())),
    )
    .await??;
    let (goaway_tx, goaway_rx) = tokio::sync::oneshot::channel::<()>();
    let driver_task = tokio::spawn(async move {
        tokio::select! {
            _ = std::future::poll_fn(|cx| driver.poll_close(cx)) => return,
            _ = goaway_rx => {}
        }
        let _ = driver.shutdown(0).await;
        let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });

    let mut stream = send_request
        .send_request(Request::get("https://localhost/drain-slow").body(())?)
        .await?;
    stream.finish().await?;
    let resp = tokio::time::timeout(IO_TIMEOUT, stream.recv_response()).await??;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut first = tokio::time::timeout(IO_TIMEOUT, stream.recv_data())
        .await??
        .context("expected initial chunk from /drain-slow")?;
    let mut body = first.copy_to_bytes(first.remaining()).to_vec();
    ensure!(body == b"start-", "unexpected initial chunk: {body:?}");

    // Send client GOAWAY while /drain-slow is still active so h3_conn.accept() returns Ok(None).
    let _ = goaway_tx.send(());
    while let Some(mut chunk) = tokio::time::timeout(IO_TIMEOUT, stream.recv_data()).await?? {
        body.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
    }
    assert_eq!(body, b"start-done");

    conn.close(quinn::VarInt::from_u32(0), b"done");
    driver_task.abort();
    let _ = driver_task.await;
    endpoint.wait_idle().await;
    let _ = stop(srv).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_read_timeout_sends_stop_sending_h3_no_error() -> Result<()> {
    let certs = CertDir::create();
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(&format!(
            "keepalive_timeout_secs = 1\n{}",
            certs.tls_extra("[http.http3]\n")
        ))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);
    let mut client = H3Client::connect(udp_addr, &certs, false).await?;
    let raw_conn = client.conn.clone();

    // Send a minimal stateless QPACK HEADERS frame for POST https://localhost/inspect with no FIN.
    let mut qpack = vec![0x00, 0x00, 0xd4, 0xd7, 0x50, 9];
    qpack.extend_from_slice(b"localhost");
    qpack.extend_from_slice(&[0x51, 8]);
    qpack.extend_from_slice(b"/inspect");
    let mut frame = vec![0x01, u8::try_from(qpack.len())?];
    frame.extend_from_slice(&qpack);

    let raw_check = async {
        let start = std::time::Instant::now();
        let (mut raw_send, mut raw_recv) = raw_conn.open_bi().await?;
        raw_send.write_all(&frame).await?;
        let stopped = tokio::time::timeout(Duration::from_secs(5), raw_send.stopped()).await??;
        let elapsed = start.elapsed();
        ensure!(
            elapsed >= Duration::from_millis(800),
            "STOP_SENDING arrived too early: {elapsed:?}"
        );
        assert_eq!(
            stopped.map(quinn::VarInt::into_inner),
            Some(Code::H3_NO_ERROR.value()),
            "expected STOP_SENDING(H3_NO_ERROR) on read timeout"
        );
        let mut resp_buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(5), raw_recv.read(&mut resp_buf))
            .await??
            .context("expected 408 HEADERS frame on raw stream")?;
        ensure!(
            n > 0 && resp_buf[0] == 0x01,
            "expected HEADERS frame, got {:?}",
            &resp_buf[..n]
        );
        Ok::<(), anyhow::Error>(())
    };
    let h3_check = async {
        let start = std::time::Instant::now();
        let req = Request::post("https://localhost/inspect").body(())?;
        let mut stream =
            tokio::time::timeout(IO_TIMEOUT, client.send_request.send_request(req)).await??;
        let resp = read_h3_response(&mut stream).await?;
        let elapsed = start.elapsed();
        ensure!(
            elapsed >= Duration::from_millis(800),
            "408 response arrived too early: {elapsed:?}"
        );
        assert_eq!(resp.status, StatusCode::REQUEST_TIMEOUT);
        Ok::<(), anyhow::Error>(())
    };
    let (raw_res, h3_res) = tokio::join!(raw_check, h3_check);
    raw_res?;
    h3_res?;

    client.close().await;
    let _ = stop(srv).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_forced_drain_resets_partial_stream_with_internal_error() -> Result<()> {
    let certs = CertDir::create();
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .toml("[server]\nstop_timeout_secs = 2\n")
        .http_extra(&certs.tls_extra("[http.http3]\n"))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);
    let mut client = H3Client::connect(udp_addr, &certs, false).await?;

    let mut stream = client
        .send_request
        .send_request(Request::get("https://localhost/partial-hang").body(())?)
        .await?;
    stream.finish().await?;
    let resp = tokio::time::timeout(IO_TIMEOUT, stream.recv_response()).await??;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut first = tokio::time::timeout(IO_TIMEOUT, stream.recv_data())
        .await??
        .context("expected initial chunk from /partial-hang")?;
    assert_eq!(first.copy_to_bytes(first.remaining()).as_ref(), b"start-");

    // stop_timeout_secs = 2 yields drain_grace = 1 s, dropping QuicSendStream mid-response before sleep(3) ends.
    let stop_task = tokio::spawn(stop(srv));
    let err = loop {
        match tokio::time::timeout(Duration::from_secs(5), stream.recv_data()).await? {
            Ok(Some(_)) => continue,
            Ok(None) => anyhow::bail!("truncated stream unexpectedly ended with clean FIN"),
            Err(err) => break err,
        }
    };
    let stream_internal_err = matches!(
        err,
        h3::error::StreamError::RemoteTerminate {
            code: Code::H3_INTERNAL_ERROR,
            ..
        } | h3::error::StreamError::StreamError {
            code: Code::H3_INTERNAL_ERROR,
            ..
        }
    );
    let conn_internal_err = matches!(
        client.conn.close_reason(),
        Some(quinn::ConnectionError::ApplicationClosed(close))
            if close.error_code.into_inner() == Code::H3_INTERNAL_ERROR.value()
    );
    ensure!(
        stream_internal_err || conn_internal_err,
        "expected H3_INTERNAL_ERROR on forced-drain truncated stream, got err={err:?} close={:?}",
        client.conn.close_reason()
    );
    client.close().await;
    let _ = stop_task.await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_idle_timeout_closes_idle_quic_connection() -> Result<()> {
    let certs = CertDir::create();
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(&certs.tls_extra("[http.http3]\nidle_timeout_secs = 1\n"))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);
    let mut client = H3Client::connect(udp_addr, &certs, false).await?;
    let resp = h3_get(&mut client, "https://localhost/fast").await?;
    assert_eq!(resp.status, StatusCode::OK);

    // QUIC idle timeout is silent (RFC 9000 §10.1), so the client sees a reset or timeout after the server drops the connection.
    tokio::time::sleep(Duration::from_millis(1600)).await;
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        h3_get(&mut client, "https://localhost/fast"),
    )
    .await;
    ensure!(
        !matches!(err, Ok(Ok(_))),
        "idle QUIC connection must be dropped by server after idle_timeout_secs"
    );
    client.close().await;
    let _ = stop(srv).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http3_otel_span_records_protocol_version_3() -> Result<()> {
    let certs = CertDir::create();
    let collector = MockCollector::start(CollectorProto::Http);
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .env("OTEL_BSP_SCHEDULE_DELAY", "100")
        .http_extra(&certs.tls_extra("[http.http3]\n"))
        .toml(&format!(
            "[otel]\nendpoint = \"http://{}\"\nprotocol = \"http/protobuf\"\nservice_name = \"rapira-h3-e2e\"\n",
            collector.addr
        ))
        .spawn();
    let udp_addr = logged_h3_udp_addr(&srv);
    let mut client = H3Client::connect(udp_addr, &certs, false).await?;
    let resp = h3_get(&mut client, "https://api.example.test:9443/fast").await?;
    assert_eq!(resp.status, StatusCode::OK);

    let exports = wait_spans(&srv, &collector, 1);
    let (_rs, _ss, span) = find_span(&exports, "GET");
    let attrs = attrs_map(&span.attributes);
    assert_eq!(
        attrs.get("network.protocol.version"),
        Some(&ProtoValue::StringValue("3".to_owned())),
        "attrs={attrs:?}"
    );
    assert_eq!(
        attrs.get("url.scheme"),
        Some(&ProtoValue::StringValue("https".to_owned())),
        "attrs={attrs:?}"
    );
    assert_eq!(
        attrs.get("server.address"),
        Some(&ProtoValue::StringValue("api.example.test".to_owned())),
        "attrs={attrs:?}"
    );
    assert_eq!(
        attrs.get("server.port"),
        Some(&ProtoValue::IntValue(9443)),
        "attrs={attrs:?}"
    );
    client.close().await;
    let _ = stop(srv).await;
    Ok(())
}

#[test]
fn http3_boot_failures_reject_invalid_configs() {
    let certs = CertDir::create();
    let cases = [
        (
            "http3 without tls",
            "[http.http3]\n".to_owned(),
            "[http.http3] requires [http.tls]",
        ),
        (
            "http3 unix listen override",
            certs.tls_extra("[http.http3]\nlisten = \"unix:/tmp/h3.sock\"\n"),
            "http.http3.listen does not support unix sockets",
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
