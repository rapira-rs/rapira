//! End-to-end TLS and mTLS tests for the HTTP and gRPC listeners.

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use http::Method;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rapira_config::Mode;
use rapira_net::ListenAddr;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SerialNumber};
use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tests::fixture;
use tests::grpc::{ECHO_PATH, echo, envelope};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::harness::{Spawn, diagnostics};
use crate::otel_collector::{CollectorProto, MockCollector, attrs_map, find_span, wait_spans};
use opentelemetry_proto::tonic::common::v1::any_value::Value as ProtoValue;

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct CertDir {
    path: PathBuf,
    ca_pem: Vec<u8>,
    server_cert: PathBuf,
    server_key: PathBuf,
    wrong_key: PathBuf,
    client_ca: PathBuf,
    client_cert_pem: Vec<u8>,
    client_key_pem: Vec<u8>,
    client_fingerprint: String,
    wrong_client_cert_pem: Vec<u8>,
    wrong_client_key_pem: Vec<u8>,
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

fn make_ca(name: &str) -> (rcgen::Certificate, CertificateParams, KeyPair) {
    let mut params = CertificateParams::new(Vec::new()).expect("CA params");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    let key = KeyPair::generate().expect("CA key");
    let cert = params.self_signed(&key).expect("CA cert");
    (cert, params, key)
}

fn make_leaf(
    issuer: &Issuer<'_, KeyPair>,
    sans: Vec<String>,
    serial: Vec<u8>,
    org: Option<&str>,
) -> (rcgen::Certificate, KeyPair) {
    let mut params = CertificateParams::new(sans).expect("leaf params");
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    if let Some(org) = org {
        params
            .distinguished_name
            .push(DnType::OrganizationName, org);
    }
    let key = KeyPair::generate().expect("leaf key");
    let cert = params.signed_by(&key, issuer).expect("leaf cert");
    (cert, key)
}

impl CertDir {
    fn create() -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rapira-tls-e2e-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create cert temp dir");

        let (ca, ca_params, ca_key) = make_ca("Rapira E2E CA");
        let ca_issuer = Issuer::new(ca_params, ca_key);
        let (server, server_key) = make_leaf(
            &ca_issuer,
            vec!["localhost".to_owned(), "127.0.0.1".to_owned()],
            vec![0x01, 0x02],
            Some("Server Org"),
        );
        let (client, client_key) = make_leaf(
            &ca_issuer,
            vec!["client.local".to_owned()],
            vec![0x00, 0x8a, 0x12],
            Some("Rapira Test Org"),
        );
        let (_wrong_ca, wrong_ca_params, wrong_ca_key) = make_ca("Untrusted CA");
        let wrong_issuer = Issuer::new(wrong_ca_params, wrong_ca_key);
        let (wrong_client, wrong_client_key) = make_leaf(
            &wrong_issuer,
            vec!["evil.local".to_owned()],
            vec![0x09],
            Some("Evil Org"),
        );
        let wrong_key = KeyPair::generate().expect("wrong key");

        let server_cert = path.join("server.pem");
        let server_key_path = path.join("server.key");
        let wrong_key_path = path.join("wrong.key");
        let client_ca = path.join("ca.pem");
        let ca_pem = ca.pem().into_bytes();

        std::fs::write(&server_cert, server.pem()).expect("write server cert");
        std::fs::write(&server_key_path, server_key.serialize_pem()).expect("write server key");
        std::fs::write(&wrong_key_path, wrong_key.serialize_pem()).expect("write wrong key");
        std::fs::write(&client_ca, &ca_pem).expect("write client CA");

        Self {
            path,
            ca_pem,
            server_cert,
            server_key: server_key_path,
            wrong_key: wrong_key_path,
            client_ca,
            client_cert_pem: client.pem().into_bytes(),
            client_key_pem: client_key.serialize_pem().into_bytes(),
            client_fingerprint: hex_lower(&Sha256::digest(client.der().as_ref())),
            wrong_client_cert_pem: wrong_client.pem().into_bytes(),
            wrong_client_key_pem: wrong_client_key.serialize_pem().into_bytes(),
        }
    }

    fn tls_table(
        &self,
        section: &str,
        client_auth: Option<&str>,
        min_version: Option<&str>,
    ) -> String {
        let mut out = format!(
            "[{section}.tls]\ncert = \"{}\"\nkey = \"{}\"\n",
            self.server_cert.display(),
            self.server_key.display()
        );
        if let Some(auth) = client_auth {
            let _ = writeln!(out, "client_ca = \"{}\"", self.client_ca.display());
            let _ = writeln!(out, "client_auth = \"{auth}\"");
        }
        if let Some(min) = min_version {
            let _ = writeln!(out, "min_version = \"{min}\"");
        }
        out
    }

    fn missing_cert(&self) -> PathBuf {
        self.path.join("does-not-exist.pem")
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("client runtime")
}

fn connector(
    ca_pem: &[u8],
    versions: &[&'static rustls::SupportedProtocolVersion],
    alpn: &[&[u8]],
    client_cert: Option<(&[u8], &[u8])>,
) -> TlsConnector {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    for item in CertificateDer::pem_slice_iter(ca_pem) {
        roots.add(item.expect("CA cert DER")).expect("add CA");
    }
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .expect("protocol versions")
        .with_root_certificates(roots);
    let mut config = match client_cert {
        None => builder.with_no_client_auth(),
        Some((cert_pem, key_pem)) => {
            let certs: Vec<_> = CertificateDer::pem_slice_iter(cert_pem)
                .map(|r| r.expect("client cert DER"))
                .collect();
            let key = PrivateKeyDer::from_pem_slice(key_pem).expect("client key DER");
            builder
                .with_client_auth_cert(certs, key)
                .expect("client auth cert")
        }
    };
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    TlsConnector::from(Arc::new(config))
}

async fn https_get_json(
    addr: SocketAddr,
    conn: &TlsConnector,
    path: &str,
) -> anyhow::Result<Value> {
    let tcp = TcpStream::connect(addr).await?;
    let sni = ServerName::try_from("localhost")?;
    let tls = conn.connect(sni, tcp).await?;
    let (mut send, driver) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
    tokio::spawn(async move {
        let _ = driver.await;
    });
    let req = http::Request::builder()
        .method(Method::GET)
        .uri(path)
        .header("host", "localhost")
        .body(Full::new(Bytes::new()))?;
    let resp = send.send_request(req).await?;
    assert_eq!(resp.status(), 200);
    let body = resp.into_body().collect().await?.to_bytes();
    Ok(serde_json::from_slice(&body)?)
}

fn decode_echo_json(body: &[u8]) -> Value {
    let envelopes = tests::grpc::envelopes(body);
    assert_eq!(envelopes.len(), 1, "expected one gRPC response envelope");
    let msg = envelopes[0].message.as_ref();
    assert_eq!(
        msg.first(),
        Some(&0x0a),
        "expected field 1 length-delimited"
    );
    let mut len = 0usize;
    let mut shift = 0u32;
    let mut pos = 1usize;
    loop {
        let b = msg[pos];
        pos += 1;
        len |= usize::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    serde_json::from_slice(&msg[pos..pos + len]).expect("decode EchoResponse JSON")
}

#[test]
fn http_tls_dispatcher_populates_request_tls_and_enforces_min_version() {
    let certs = CertDir::create();
    let rt = runtime();

    // Default min_version = 1.2 accepts TLS 1.3 and TLS 1.2.
    let srv = Spawn::http(Mode::Dispatcher, fixture("tls/http_dispatcher.php"))
        .http_extra(&certs.tls_table("http", None, None))
        .spawn();
    let tls13 = connector(
        &certs.ca_pem,
        &[&rustls::version::TLS13],
        &[b"http/1.1"],
        None,
    );
    let got13 = rt
        .block_on(https_get_json(srv.addr, &tls13, "/hello"))
        .unwrap_or_else(|e| panic!("TLS 1.3 request failed: {e:#}\n{}", diagnostics(&srv)));
    assert!(
        got13["uri"]
            .as_str()
            .is_some_and(|u| u.starts_with("https://")),
        "got={got13}"
    );
    assert_eq!(got13["protocol"], "HTTP/1.1");
    assert_eq!(got13["tls"]["version"], "TLSv1.3");
    assert!(
        got13["tls"]["cipher"]
            .as_str()
            .is_some_and(|c| c.starts_with("TLS_")),
        "got={got13}"
    );
    assert_eq!(got13["tls"]["negotiatedProtocol"], "http/1.1");
    assert_eq!(got13["tls"]["requestedServerName"], "localhost");
    assert!(got13["tls"]["certSerial"].is_null());
    assert!(got13["tls"]["certOrganization"].is_null());
    assert!(got13["tls"]["certFingerprint"].is_null());

    let tls12 = connector(
        &certs.ca_pem,
        &[&rustls::version::TLS12],
        &[b"http/1.1"],
        None,
    );
    let got12 = rt
        .block_on(https_get_json(srv.addr, &tls12, "/hello"))
        .unwrap_or_else(|e| panic!("TLS 1.2 request failed: {e:#}\n{}", diagnostics(&srv)));
    assert_eq!(got12["tls"]["version"], "TLSv1.2");
    drop(srv);

    // min_version = "1.3" rejects TLS 1.2.
    let srv13 = Spawn::http(Mode::Dispatcher, fixture("tls/http_dispatcher.php"))
        .http_extra(&certs.tls_table("http", None, Some("1.3")))
        .spawn();
    let err = rt.block_on(https_get_json(srv13.addr, &tls12, "/hello"));
    assert!(
        err.is_err(),
        "expected TLS 1.2 rejection with min_version=1.3"
    );
}

#[test]
fn http_tls_worker_sets_https_server_vars() {
    let certs = CertDir::create();
    let rt = runtime();
    let srv = Spawn::http(Mode::Worker, fixture("tls/http_worker.php"))
        .http_extra(&certs.tls_table("http", None, None))
        .spawn();
    let tls13 = connector(
        &certs.ca_pem,
        &[&rustls::version::TLS13],
        &[b"http/1.1"],
        None,
    );
    let got = rt
        .block_on(https_get_json(srv.addr, &tls13, "/"))
        .unwrap_or_else(|e| panic!("worker TLS failed: {e:#}\n{}", diagnostics(&srv)));
    assert_eq!(got["https"], "on");
    assert_eq!(got["request_scheme"], "https");
}

#[test]
fn http_mtls_modes_enforce_client_certificates() {
    let certs = CertDir::create();
    let rt = runtime();

    #[derive(Clone, Copy)]
    enum CertKind {
        None,
        Valid,
        WrongCa,
    }
    struct Case {
        name: &'static str,
        mode: &'static str,
        cert: CertKind,
        want_ok: bool,
        want_cert_fields: bool,
    }
    let cases = [
        Case {
            name: "required accepts valid client cert",
            mode: "required",
            cert: CertKind::Valid,
            want_ok: true,
            want_cert_fields: true,
        },
        Case {
            name: "required rejects missing client cert",
            mode: "required",
            cert: CertKind::None,
            want_ok: false,
            want_cert_fields: false,
        },
        Case {
            name: "required rejects untrusted client cert",
            mode: "required",
            cert: CertKind::WrongCa,
            want_ok: false,
            want_cert_fields: false,
        },
        Case {
            name: "optional accepts missing client cert",
            mode: "optional",
            cert: CertKind::None,
            want_ok: true,
            want_cert_fields: false,
        },
        Case {
            name: "optional accepts valid client cert",
            mode: "optional",
            cert: CertKind::Valid,
            want_ok: true,
            want_cert_fields: true,
        },
        Case {
            name: "optional rejects untrusted client cert",
            mode: "optional",
            cert: CertKind::WrongCa,
            want_ok: false,
            want_cert_fields: false,
        },
    ];

    for mode in ["required", "optional"] {
        let srv = Spawn::http(Mode::Dispatcher, fixture("tls/http_dispatcher.php"))
            .http_extra(&certs.tls_table("http", Some(mode), None))
            .spawn();
        for case in cases.iter().filter(|c| c.mode == mode) {
            let client_cert = match case.cert {
                CertKind::None => None,
                CertKind::Valid => Some((
                    certs.client_cert_pem.as_slice(),
                    certs.client_key_pem.as_slice(),
                )),
                CertKind::WrongCa => Some((
                    certs.wrong_client_cert_pem.as_slice(),
                    certs.wrong_client_key_pem.as_slice(),
                )),
            };
            let conn = connector(
                &certs.ca_pem,
                &[&rustls::version::TLS13],
                &[b"http/1.1"],
                client_cert,
            );
            let res = rt.block_on(https_get_json(srv.addr, &conn, "/"));
            if case.want_ok {
                let got =
                    res.unwrap_or_else(|e| panic!("{}: {e:#}\n{}", case.name, diagnostics(&srv)));
                if case.want_cert_fields {
                    assert_eq!(got["tls"]["certSerial"], "8a12", "{}", case.name);
                    assert_eq!(
                        got["tls"]["certOrganization"], "Rapira Test Org",
                        "{}",
                        case.name
                    );
                    assert_eq!(
                        got["tls"]["certFingerprint"],
                        certs.client_fingerprint.as_str(),
                        "{}",
                        case.name
                    );
                } else {
                    assert!(got["tls"]["certSerial"].is_null(), "{}", case.name);
                    assert!(got["tls"]["certOrganization"].is_null(), "{}", case.name);
                    assert!(got["tls"]["certFingerprint"].is_null(), "{}", case.name);
                }
            } else {
                assert!(res.is_err(), "{}: expected TLS failure", case.name);
            }
        }
    }
}

#[test]
fn grpc_tls_and_mtls_populate_context_across_reused_h2_and_http1() {
    let certs = CertDir::create();
    let rt = runtime();
    let srv = Spawn::grpc(fixture("tls/grpc_dispatcher.php"))
        .grpc_extra(&certs.tls_table("grpc", Some("required"), None))
        .spawn();

    // Reused HTTP/2 TLS connection delivers identical Context::$tls on multiple calls.
    let h2_conn = connector(
        &certs.ca_pem,
        &[&rustls::version::TLS13],
        &[b"h2"],
        Some((&certs.client_cert_pem, &certs.client_key_pem)),
    );
    let (first, second) = rt
        .block_on(async {
            let tcp = TcpStream::connect(srv.addr).await?;
            let tls = h2_conn
                .connect(ServerName::try_from("localhost")?, tcp)
                .await?;
            let (mut send, driver) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                    .await?;
            tokio::spawn(async move {
                let _ = driver.await;
            });
            let mut results = Vec::new();
            for _ in 0..2 {
                let req = http::Request::builder()
                    .method(Method::POST)
                    .uri(format!("https://localhost{ECHO_PATH}"))
                    .header("content-type", "application/grpc")
                    .header("te", "trailers")
                    .body(Full::new(Bytes::from(envelope(&echo("hi")))))?;
                let resp = send.send_request(req).await?;
                assert_eq!(resp.status(), 200);
                let collected = resp.into_body().collect().await?;
                results.push(decode_echo_json(&collected.to_bytes()));
            }
            Ok::<_, anyhow::Error>((results.remove(0), results.remove(0)))
        })
        .unwrap_or_else(|e| panic!("gRPC H2 TLS failed: {e:#}\n{}", diagnostics(&srv)));

    for (idx, got) in [first, second].into_iter().enumerate() {
        assert_eq!(got["protocol"], "grpc", "call {idx}");
        assert_eq!(got["tls"]["version"], "TLSv1.3", "call {idx}");
        assert!(
            got["tls"]["cipher"]
                .as_str()
                .is_some_and(|c| c.starts_with("TLS_")),
            "call {idx}: {got}"
        );
        assert_eq!(got["tls"]["negotiatedProtocol"], "h2", "call {idx}");
        assert_eq!(got["tls"]["requestedServerName"], "localhost", "call {idx}");
        assert_eq!(got["tls"]["certSerial"], "8a12", "call {idx}");
        assert_eq!(
            got["tls"]["certOrganization"], "Rapira Test Org",
            "call {idx}"
        );
        assert_eq!(
            got["tls"]["certFingerprint"],
            certs.client_fingerprint.as_str(),
            "call {idx}"
        );
    }

    // Connect over HTTP/1.1 TLS negotiates http/1.1 ALPN.
    let h1_conn = connector(
        &certs.ca_pem,
        &[&rustls::version::TLS13],
        &[b"http/1.1"],
        Some((&certs.client_cert_pem, &certs.client_key_pem)),
    );
    let connect_got = rt
        .block_on(async {
            let tcp = TcpStream::connect(srv.addr).await?;
            let tls = h1_conn
                .connect(ServerName::try_from("localhost")?, tcp)
                .await?;
            let (mut send, driver) =
                hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
            tokio::spawn(async move {
                let _ = driver.await;
            });
            let req = http::Request::builder()
                .method(Method::POST)
                .uri(ECHO_PATH)
                .header("host", "localhost")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(br#"{"text":"hi"}"#)))?;
            let resp = send.send_request(req).await?;
            assert_eq!(resp.status(), 200);
            let body: Value =
                serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
            let text = body["text"].as_str().expect("Connect text field");
            Ok::<_, anyhow::Error>(serde_json::from_str::<Value>(text)?)
        })
        .unwrap_or_else(|e| panic!("Connect HTTP/1.1 TLS failed: {e:#}\n{}", diagnostics(&srv)));
    assert_eq!(connect_got["protocol"], "connect");
    assert_eq!(connect_got["tls"]["negotiatedProtocol"], "http/1.1");
    assert_eq!(connect_got["tls"]["certSerial"], "8a12");

    // Required mTLS rejects client without certificate.
    // In TLS 1.3, the server alert can arrive after client Finished, so send a request.
    let no_cert = connector(&certs.ca_pem, &[&rustls::version::TLS13], &[b"h2"], None);
    let rejected = rt.block_on(async {
        let tcp = TcpStream::connect(srv.addr).await?;
        let tls = no_cert
            .connect(ServerName::try_from("localhost").expect("valid SNI"), tcp)
            .await?;
        let (mut send, driver) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
        tokio::spawn(async move {
            let _ = driver.await;
        });
        let req = http::Request::builder()
            .method(Method::POST)
            .uri(format!("https://localhost{ECHO_PATH}"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(Full::new(Bytes::from(envelope(&echo("hi")))))?;
        let resp = send.send_request(req).await?;
        let _ = resp.into_body().collect().await?;
        Ok::<_, anyhow::Error>(())
    });
    assert!(
        rejected.is_err(),
        "expected gRPC mTLS rejection without cert"
    );
}

#[test]
fn tls_boot_failures_report_clear_errors() {
    let certs = CertDir::create();
    let unix_path = Path::new("/tmp/rapira-tls-unix-test.sock");
    let missing_cert = certs.missing_cert();
    let bad_key_http = format!(
        "[http.tls]\ncert = \"{}\"\nkey = \"{}\"\n",
        certs.server_cert.display(),
        certs.wrong_key.display()
    );
    let missing_cert_http = format!(
        "[http.tls]\ncert = \"{}\"\nkey = \"{}\"\n",
        missing_cert.display(),
        certs.server_key.display()
    );
    let req_without_ca_http = format!(
        "[http.tls]\ncert = \"{}\"\nkey = \"{}\"\nclient_auth = \"required\"\n",
        certs.server_cert.display(),
        certs.server_key.display()
    );
    let ca_with_none_http = format!(
        "[http.tls]\ncert = \"{}\"\nkey = \"{}\"\nclient_ca = \"{}\"\n",
        certs.server_cert.display(),
        certs.server_key.display(),
        certs.client_ca.display()
    );

    let http_cases = [
        (
            "http.tls on unix listener",
            true,
            certs.tls_table("http", None, None),
            "http.tls is not supported on unix listeners",
        ),
        (
            "http.tls missing cert",
            false,
            missing_cert_http,
            "reading TLS certificate",
        ),
        (
            "http.tls mismatched key",
            false,
            bad_key_http,
            "configuring TLS certificate and private key",
        ),
        (
            "http.tls required without client_ca",
            false,
            req_without_ca_http,
            "http.tls.client_ca is required when http.tls.client_auth is \"required\"",
        ),
        (
            "http.tls client_ca with client_auth none",
            false,
            ca_with_none_http,
            "http.tls.client_ca is configured but http.tls.client_auth is \"none\"",
        ),
    ];

    for (name, unix, extra, want) in http_cases {
        let mut spawn =
            Spawn::http(Mode::Dispatcher, fixture("tls/http_dispatcher.php")).http_extra(&extra);
        if unix {
            spawn = spawn.http_listen(ListenAddr::Unix(unix_path.to_owned()));
        }
        let err = spawn.boot_failure();
        assert!(err.log.contains(want), "{name}: got={}", err.log);
    }

    let grpc_err = Spawn::grpc(fixture("tls/grpc_dispatcher.php"))
        .grpc_listen(ListenAddr::Unix(unix_path.to_owned()))
        .grpc_extra(&certs.tls_table("grpc", None, None))
        .boot_failure();
    assert!(
        grpc_err
            .log
            .contains("grpc.tls is not supported on unix listeners"),
        "grpc.tls unix: got={}",
        grpc_err.log
    );
}

#[test]
fn otel_http_server_span_records_https_scheme() {
    let certs = CertDir::create();
    let collector = MockCollector::start(CollectorProto::Http);
    let srv = Spawn::http(Mode::Dispatcher, fixture("tls/http_dispatcher.php"))
        .env("OTEL_BSP_SCHEDULE_DELAY", "100")
        .http_extra(&certs.tls_table("http", None, None))
        .toml(&format!(
            "[otel]\nendpoint = \"http://{}\"\nprotocol = \"http/protobuf\"\nservice_name = \"rapira-tls-e2e\"\n",
            collector.addr
        ))
        .spawn();
    let rt = runtime();
    let tls13 = connector(
        &certs.ca_pem,
        &[&rustls::version::TLS13],
        &[b"http/1.1"],
        None,
    );
    let _ = rt
        .block_on(https_get_json(srv.addr, &tls13, "/secure"))
        .unwrap_or_else(|e| panic!("HTTPS OTel request failed: {e:#}\n{}", diagnostics(&srv)));

    let exports = wait_spans(&srv, &collector, 1);
    let (_rs, _ss, span) = find_span(&exports, "GET");
    let attrs = attrs_map(&span.attributes);
    assert_eq!(
        attrs.get("url.scheme"),
        Some(&ProtoValue::StringValue("https".to_owned())),
        "attrs={attrs:?}"
    );
}
