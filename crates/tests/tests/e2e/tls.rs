//! End-to-end TLS and mTLS tests for the HTTP and gRPC listeners.

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use http::Method;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rapira_config::Mode;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SerialNumber};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{AlertDescription, RootCertStore};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tests::fixture;
use tests::grpc::{ECHO_PATH, echo, envelope};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::harness::{Spawn, diagnostics};
use crate::otel_collector::{CollectorProto, MockCollector, attrs_map, find_span, wait_spans};
use opentelemetry_proto::tonic::common::v1::any_value::Value as ProtoValue;

const IO_TIMEOUT: Duration = Duration::from_secs(10);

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

struct Ca {
    cert: rcgen::Certificate,
    params: CertificateParams,
    key: KeyPair,
}

struct ClientIdentity<'a> {
    cert_pem: &'a [u8],
    key_pem: &'a [u8],
}

fn make_ca(name: &str) -> Ca {
    let mut params = CertificateParams::new(Vec::new()).expect("CA params");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    let key = KeyPair::generate().expect("CA key");
    let cert = params.self_signed(&key).expect("CA cert");
    Ca { cert, params, key }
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

        let ca = make_ca("Rapira E2E CA");
        let ca_issuer = Issuer::new(ca.params, ca.key);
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
        let wrong_ca = make_ca("Untrusted CA");
        let wrong_issuer = Issuer::new(wrong_ca.params, wrong_ca.key);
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
        let ca_pem = ca.cert.pem().into_bytes();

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
    client_cert: Option<ClientIdentity<'_>>,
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
        Some(identity) => {
            let certs: Vec<_> = CertificateDer::pem_slice_iter(identity.cert_pem)
                .map(|r| r.expect("client cert DER"))
                .collect();
            let key = PrivateKeyDer::from_pem_slice(identity.key_pem).expect("client key DER");
            builder
                .with_client_auth_cert(certs, key)
                .expect("client auth cert")
        }
    };
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    TlsConnector::from(Arc::new(config))
}

fn received_alert(err: &anyhow::Error) -> Option<AlertDescription> {
    for cause in err.chain() {
        let rustls_err = cause.downcast_ref::<rustls::Error>().or_else(|| {
            cause
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::get_ref)
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        });
        if let Some(rustls::Error::AlertReceived(alert)) = rustls_err {
            return Some(*alert);
        }
    }
    None
}

fn assert_tls_alert(err: &anyhow::Error, expected: &[AlertDescription], label: &str) {
    let alert = received_alert(err)
        .unwrap_or_else(|| panic!("{label}: expected TLS alert {expected:?}, got {err:#}"));
    assert!(
        expected.contains(&alert),
        "{label}: expected TLS alert {expected:?}, got {alert:?} ({err:#})"
    );
}

async fn with_timeout<T>(
    fut: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match tokio::time::timeout(IO_TIMEOUT, fut).await {
        Ok(res) => res,
        Err(_) => Err(anyhow::anyhow!("TLS I/O timed out after {IO_TIMEOUT:?}")),
    }
}

async fn tls_handshake_error(addr: SocketAddr, conn: &TlsConnector) -> anyhow::Error {
    with_timeout(async {
        let tcp = TcpStream::connect(addr).await?;
        let mut tls = conn
            .connect(ServerName::try_from("localhost")?, tcp)
            .await?;
        let mut buf = [0u8; 1];
        let n = tls.read(&mut buf).await?;
        Err::<(), anyhow::Error>(anyhow::anyhow!(
            "expected TLS rejection alert, read {n} bytes"
        ))
    })
    .await
    .expect_err("expected TLS handshake rejection")
}

async fn https_get_json(
    addr: SocketAddr,
    conn: &TlsConnector,
    path: &str,
) -> anyhow::Result<Value> {
    with_timeout(async {
        let tcp = TcpStream::connect(addr).await?;
        let sni = ServerName::try_from("localhost")?;
        let tls = conn.connect(sni, tcp).await?;
        let (mut send, driver) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
        let driver = tokio::spawn(driver);
        let req = http::Request::builder()
            .method(Method::GET)
            .uri(path)
            .header("host", "localhost")
            .body(Full::new(Bytes::new()))?;
        let res = async {
            let resp = send.send_request(req).await?;
            anyhow::ensure!(
                resp.status() == 200,
                "unexpected HTTP status {}",
                resp.status()
            );
            let body = resp.into_body().collect().await?.to_bytes();
            Ok::<_, anyhow::Error>(serde_json::from_slice(&body)?)
        }
        .await;
        drop(send);
        driver.abort();
        let _ = driver.await;
        res
    })
    .await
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
    let mut srv = Spawn::http(Mode::Dispatcher, fixture("tls/http_dispatcher.php"))
        .json_log()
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

    // Plain HTTP on the HTTPS listener fails without HTTP/1 response or ERROR logs.
    let plain_reply = rt
        .block_on(with_timeout(async {
            let mut tcp = TcpStream::connect(srv.addr).await?;
            tcp.write_all(b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await?;
            let mut buf = [0u8; 64];
            let n = tcp.read(&mut buf).await.unwrap_or(0);
            Ok(buf[..n].to_vec())
        }))
        .unwrap_or_else(|e| panic!("plain HTTP probe failed: {e:#}\n{}", diagnostics(&srv)));
    assert!(
        !plain_reply.starts_with(b"HTTP/1."),
        "expected non-HTTP response or close, got {:?}",
        String::from_utf8_lossy(&plain_reply)
    );
    let after_plain = rt
        .block_on(https_get_json(srv.addr, &tls13, "/hello"))
        .unwrap_or_else(|e| {
            panic!(
                "HTTPS after plain probe failed: {e:#}\n{}",
                diagnostics(&srv)
            )
        });
    assert_eq!(after_plain["tls"]["version"], "TLSv1.3");
    srv.stop();
    let log_records = tests::server_log::records(&srv.log_file());
    assert!(
        !log_records.is_empty(),
        "expected JSON log records from server"
    );
    let error_records: Vec<_> = log_records
        .iter()
        .filter(|r| r.level == tracing::Level::ERROR)
        .collect();
    assert!(
        error_records.is_empty(),
        "plain HTTP probe logged ERROR records: {error_records:?}"
    );
    drop(srv);

    // min_version = "1.3" accepts TLS 1.3 and rejects TLS 1.2.
    let srv13 = Spawn::http(Mode::Dispatcher, fixture("tls/http_dispatcher.php"))
        .http_extra(&certs.tls_table("http", None, Some("1.3")))
        .spawn();
    let got_srv13 = rt
        .block_on(https_get_json(srv13.addr, &tls13, "/hello"))
        .unwrap_or_else(|e| {
            panic!(
                "TLS 1.3 on min_version=1.3 failed: {e:#}\n{}",
                diagnostics(&srv13)
            )
        });
    assert_eq!(got_srv13["tls"]["version"], "TLSv1.3");
    let err = rt.block_on(tls_handshake_error(srv13.addr, &tls12));
    assert_tls_alert(
        &err,
        &[AlertDescription::ProtocolVersion],
        "min_version=1.3",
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
    assert_eq!(got["server_port"], srv.addr.port().to_string());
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
        want_alerts: &'static [AlertDescription],
    }
    let cases = [
        Case {
            name: "required accepts valid client cert",
            mode: "required",
            cert: CertKind::Valid,
            want_ok: true,
            want_cert_fields: true,
            want_alerts: &[],
        },
        Case {
            name: "required rejects missing client cert",
            mode: "required",
            cert: CertKind::None,
            want_ok: false,
            want_cert_fields: false,
            want_alerts: &[AlertDescription::CertificateRequired],
        },
        Case {
            name: "required rejects untrusted client cert",
            mode: "required",
            cert: CertKind::WrongCa,
            want_ok: false,
            want_cert_fields: false,
            want_alerts: &[
                AlertDescription::UnknownCA,
                AlertDescription::BadCertificate,
            ],
        },
        Case {
            name: "optional accepts missing client cert",
            mode: "optional",
            cert: CertKind::None,
            want_ok: true,
            want_cert_fields: false,
            want_alerts: &[],
        },
        Case {
            name: "optional accepts valid client cert",
            mode: "optional",
            cert: CertKind::Valid,
            want_ok: true,
            want_cert_fields: true,
            want_alerts: &[],
        },
        Case {
            name: "optional rejects untrusted client cert",
            mode: "optional",
            cert: CertKind::WrongCa,
            want_ok: false,
            want_cert_fields: false,
            want_alerts: &[
                AlertDescription::UnknownCA,
                AlertDescription::BadCertificate,
            ],
        },
    ];

    for mode in ["required", "optional"] {
        let srv = Spawn::http(Mode::Dispatcher, fixture("tls/http_dispatcher.php"))
            .http_extra(&certs.tls_table("http", Some(mode), None))
            .spawn();
        for case in cases.iter().filter(|c| c.mode == mode) {
            let client_cert = match case.cert {
                CertKind::None => None,
                CertKind::Valid => Some(ClientIdentity {
                    cert_pem: certs.client_cert_pem.as_slice(),
                    key_pem: certs.client_key_pem.as_slice(),
                }),
                CertKind::WrongCa => Some(ClientIdentity {
                    cert_pem: certs.wrong_client_cert_pem.as_slice(),
                    key_pem: certs.wrong_client_key_pem.as_slice(),
                }),
            };
            let conn = connector(
                &certs.ca_pem,
                &[&rustls::version::TLS13],
                &[b"http/1.1"],
                client_cert,
            );
            if case.want_ok {
                let got = rt
                    .block_on(https_get_json(srv.addr, &conn, "/"))
                    .unwrap_or_else(|e| panic!("{}: {e:#}\n{}", case.name, diagnostics(&srv)));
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
                let err = rt.block_on(tls_handshake_error(srv.addr, &conn));
                assert_tls_alert(&err, case.want_alerts, case.name);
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

    // Concurrent HTTP/2 TLS calls deliver identical Context::$tls on one connection.
    let h2_conn = connector(
        &certs.ca_pem,
        &[&rustls::version::TLS13],
        &[b"h2"],
        Some(ClientIdentity {
            cert_pem: &certs.client_cert_pem,
            key_pem: &certs.client_key_pem,
        }),
    );
    let (first, second) = rt
        .block_on(with_timeout(async {
            let tcp = TcpStream::connect(srv.addr).await?;
            let tls = h2_conn
                .connect(ServerName::try_from("localhost")?, tcp)
                .await?;
            let (send, driver) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                    .await?;
            let driver = tokio::spawn(driver);
            let send_one = |mut client: hyper::client::conn::http2::SendRequest<Full<Bytes>>| async move {
                let req = http::Request::builder()
                    .method(Method::POST)
                    .uri(format!("https://localhost{ECHO_PATH}"))
                    .header("content-type", "application/grpc")
                    .header("te", "trailers")
                    .body(Full::new(Bytes::from(envelope(&echo("hi")))))?;
                let resp = client.send_request(req).await?;
                anyhow::ensure!(
                    resp.status() == 200,
                    "unexpected gRPC HTTP status {}",
                    resp.status()
                );
                let collected = resp.into_body().collect().await?;
                Ok::<_, anyhow::Error>(decode_echo_json(&collected.to_bytes()))
            };
            let res = tokio::try_join!(send_one(send.clone()), send_one(send));
            driver.abort();
            let _ = driver.await;
            res
        }))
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
        Some(ClientIdentity {
            cert_pem: &certs.client_cert_pem,
            key_pem: &certs.client_key_pem,
        }),
    );
    let connect_got = rt
        .block_on(with_timeout(async {
            let tcp = TcpStream::connect(srv.addr).await?;
            let tls = h1_conn
                .connect(ServerName::try_from("localhost")?, tcp)
                .await?;
            let (mut send, driver) =
                hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
            let driver = tokio::spawn(driver);
            let req = http::Request::builder()
                .method(Method::POST)
                .uri(ECHO_PATH)
                .header("host", "localhost")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(br#"{"text":"hi"}"#)))?;
            let res = async {
                let resp = send.send_request(req).await?;
                anyhow::ensure!(
                    resp.status() == 200,
                    "unexpected Connect HTTP status {}",
                    resp.status()
                );
                let body: Value =
                    serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
                let text = body["text"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("missing Connect text field"))?;
                Ok::<_, anyhow::Error>(serde_json::from_str::<Value>(text)?)
            }
            .await;
            drop(send);
            driver.abort();
            let _ = driver.await;
            res
        }))
        .unwrap_or_else(|e| panic!("Connect HTTP/1.1 TLS failed: {e:#}\n{}", diagnostics(&srv)));
    assert_eq!(connect_got["protocol"], "connect");
    assert_eq!(connect_got["tls"]["negotiatedProtocol"], "http/1.1");
    assert_eq!(connect_got["tls"]["certSerial"], "8a12");

    // Required mTLS rejects a client without a certificate.
    // Read without sending application bytes so BrokenPipe cannot race the TLS 1.3 alert.
    let no_cert = connector(&certs.ca_pem, &[&rustls::version::TLS13], &[b"h2"], None);
    let rejected = rt.block_on(tls_handshake_error(srv.addr, &no_cert));
    assert_tls_alert(
        &rejected,
        &[AlertDescription::CertificateRequired],
        "gRPC mTLS missing cert",
    );
}

#[test]
fn tls_boot_failures_report_clear_errors() {
    enum PluginKind {
        Http,
        Grpc,
    }
    struct BootCase {
        name: &'static str,
        plugin: PluginKind,
        extra: String,
        want: &'static str,
    }

    let certs = CertDir::create();
    let missing_cert = certs.missing_cert();
    let tls_pair = |section: &str, cert: &std::path::Path, key: &std::path::Path| {
        format!(
            "[{section}.tls]\ncert = \"{}\"\nkey = \"{}\"\n",
            cert.display(),
            key.display()
        )
    };

    let cases = [
        BootCase {
            name: "http.tls missing cert",
            plugin: PluginKind::Http,
            extra: tls_pair("http", &missing_cert, &certs.server_key),
            want: "reading TLS certificate",
        },
        BootCase {
            name: "http.tls mismatched key",
            plugin: PluginKind::Http,
            extra: tls_pair("http", &certs.server_cert, &certs.wrong_key),
            want: "configuring TLS certificate and private key",
        },
        BootCase {
            name: "grpc.tls missing cert",
            plugin: PluginKind::Grpc,
            extra: tls_pair("grpc", &missing_cert, &certs.server_key),
            want: "reading TLS certificate",
        },
        BootCase {
            name: "grpc.tls mismatched key",
            plugin: PluginKind::Grpc,
            extra: tls_pair("grpc", &certs.server_cert, &certs.wrong_key),
            want: "configuring TLS certificate and private key",
        },
    ];

    for case in cases {
        let err = match case.plugin {
            PluginKind::Http => Spawn::http(Mode::Dispatcher, fixture("tls/http_dispatcher.php"))
                .http_extra(&case.extra)
                .boot_failure(),
            PluginKind::Grpc => Spawn::grpc(fixture("tls/grpc_dispatcher.php"))
                .grpc_extra(&case.extra)
                .boot_failure(),
        };
        assert!(
            !err.status.success(),
            "{}: expected non-zero exit",
            case.name
        );
        assert!(
            err.log.contains(case.want),
            "{}: got={}",
            case.name,
            err.log
        );
    }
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
