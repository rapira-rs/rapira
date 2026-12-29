use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use rapira_config::ListenAddr;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SerialNumber};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::TlsConnector;

use super::*;

fn tcp_listen() -> ListenAddr {
    ListenAddr::Tcp(SocketAddr::from(([127, 0, 0, 1], 8443)))
}

fn unix_listen() -> ListenAddr {
    ListenAddr::Unix(PathBuf::from("/run/rapira.sock"))
}

fn parse_toml(toml: &str, listen: &ListenAddr) -> Result<Settings> {
    let section: Section = toml::from_str(toml)?;
    parse(section, Path::new("/cfg"), "http", listen)
}

#[test]
fn config_parsing_and_validation() {
    struct Case {
        name: &'static str,
        toml: &'static str,
        unix: bool,
        want: Option<Settings>,
        want_err: Option<&'static str>,
    }

    let cases = [
        Case {
            name: "minimal valid config resolves defaults",
            toml: "cert = \"s.pem\"\nkey = \"s.key\"\n",
            unix: false,
            want: Some(Settings {
                cert: PathBuf::from("/cfg/s.pem"),
                key: PathBuf::from("/cfg/s.key"),
                client_ca: None,
                client_auth: ClientAuth::None,
                min_version: MinVersion::Tls12,
                handshake_timeout: Duration::from_secs(10),
            }),
            want_err: None,
        },
        Case {
            name: "full mTLS config resolves all fields",
            toml: "cert = \"/etc/s.pem\"\nkey = \"/etc/s.key\"\nclient_ca = \"ca.pem\"\nclient_auth = \"required\"\nmin_version = \"1.3\"\nhandshake_timeout_secs = 5\n",
            unix: false,
            want: Some(Settings {
                cert: PathBuf::from("/etc/s.pem"),
                key: PathBuf::from("/etc/s.key"),
                client_ca: Some(PathBuf::from("/cfg/ca.pem")),
                client_auth: ClientAuth::Required,
                min_version: MinVersion::Tls13,
                handshake_timeout: Duration::from_secs(5),
            }),
            want_err: None,
        },
        Case {
            name: "unix listener rejected",
            toml: "cert = \"s.pem\"\nkey = \"s.key\"\n",
            unix: true,
            want: None,
            want_err: Some("http.tls is not supported on unix listeners"),
        },
        Case {
            name: "empty cert rejected",
            toml: "cert = \"  \"\nkey = \"s.key\"\n",
            unix: false,
            want: None,
            want_err: Some("http.tls.cert is required"),
        },
        Case {
            name: "empty key rejected",
            toml: "cert = \"s.pem\"\nkey = \"\"\n",
            unix: false,
            want: None,
            want_err: Some("http.tls.key is required"),
        },
        Case {
            name: "empty client_ca rejected",
            toml: "cert = \"s.pem\"\nkey = \"s.key\"\nclient_ca = \"  \"\n",
            unix: false,
            want: None,
            want_err: Some("http.tls.client_ca must not be empty"),
        },
        Case {
            name: "optional client_auth without client_ca rejected",
            toml: "cert = \"s.pem\"\nkey = \"s.key\"\nclient_auth = \"optional\"\n",
            unix: false,
            want: None,
            want_err: Some(
                "http.tls.client_ca is required when http.tls.client_auth is \"optional\"",
            ),
        },
        Case {
            name: "required client_auth without client_ca rejected",
            toml: "cert = \"s.pem\"\nkey = \"s.key\"\nclient_auth = \"required\"\n",
            unix: false,
            want: None,
            want_err: Some(
                "http.tls.client_ca is required when http.tls.client_auth is \"required\"",
            ),
        },
        Case {
            name: "client_ca with client_auth none rejected",
            toml: "cert = \"s.pem\"\nkey = \"s.key\"\nclient_ca = \"ca.pem\"\n",
            unix: false,
            want: None,
            want_err: Some("http.tls.client_ca is configured but http.tls.client_auth is \"none\""),
        },
        Case {
            name: "invalid min_version rejected",
            toml: "cert = \"s.pem\"\nkey = \"s.key\"\nmin_version = \"1.1\"\n",
            unix: false,
            want: None,
            want_err: Some("unknown variant `1.1`"),
        },
        Case {
            name: "zero handshake timeout rejected",
            toml: "cert = \"s.pem\"\nkey = \"s.key\"\nhandshake_timeout_secs = 0\n",
            unix: false,
            want: None,
            want_err: Some("http.tls.handshake_timeout_secs must be at least 1"),
        },
        Case {
            name: "unknown field rejected",
            toml: "cert = \"s.pem\"\nkey = \"s.key\"\nextra = true\n",
            unix: false,
            want: None,
            want_err: Some("unknown field `extra`"),
        },
    ];

    for case in cases {
        let listen = if case.unix {
            unix_listen()
        } else {
            tcp_listen()
        };
        let got = parse_toml(case.toml, &listen);
        match (case.want, case.want_err) {
            (Some(want), None) => assert_eq!(got.expect(case.name), want, "{}", case.name),
            (None, Some(needle)) => {
                let err = format!("{:#}", got.expect_err(case.name));
                assert!(err.contains(needle), "{}: err={err}", case.name);
            }
            _ => unreachable!(),
        }
    }
}

struct TestPki {
    ca_pem: Vec<u8>,
    server_cert_pem: Vec<u8>,
    server_key_pem: Vec<u8>,
    client_cert_pem: Vec<u8>,
    client_key_pem: Vec<u8>,
    client_fingerprint: String,
    client_no_org_cert_pem: Vec<u8>,
    client_no_org_key_pem: Vec<u8>,
    wrong_client_cert_pem: Vec<u8>,
    wrong_client_key_pem: Vec<u8>,
    wrong_key_pem: Vec<u8>,
}

fn make_ca(name: &str) -> (rcgen::Certificate, CertificateParams, KeyPair) {
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    (cert, params, key)
}

fn make_leaf(
    issuer: &Issuer<'_, KeyPair>,
    sans: Vec<String>,
    serial: Vec<u8>,
    org: Option<&str>,
) -> (rcgen::Certificate, KeyPair) {
    let mut params = CertificateParams::new(sans).unwrap();
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    if let Some(org) = org {
        params
            .distinguished_name
            .push(DnType::OrganizationName, org);
    }
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, issuer).unwrap();
    (cert, key)
}

fn test_pki() -> TestPki {
    let (ca, ca_params, ca_key) = make_ca("Rapira Test CA");
    let ca_issuer = Issuer::new(ca_params, ca_key);
    let (server, server_key) = make_leaf(
        &ca_issuer,
        vec!["localhost".to_owned()],
        vec![0x01, 0x02],
        Some("Server Org"),
    );
    let (client, client_key) = make_leaf(
        &ca_issuer,
        vec!["client.local".to_owned()],
        vec![0x00, 0x8a, 0x12],
        Some("Rapira Test Org"),
    );
    let (client_no_org, client_no_org_key) = make_leaf(
        &ca_issuer,
        vec!["no-org.local".to_owned()],
        vec![0x0a, 0x0b],
        None,
    );
    let (_wrong_ca, wrong_ca_params, wrong_ca_key) = make_ca("Untrusted CA");
    let wrong_issuer = Issuer::new(wrong_ca_params, wrong_ca_key);
    let (wrong_client, wrong_client_key) = make_leaf(
        &wrong_issuer,
        vec!["evil.local".to_owned()],
        vec![0x09],
        Some("Evil Org"),
    );
    let wrong_key = KeyPair::generate().unwrap();
    TestPki {
        ca_pem: ca.pem().into_bytes(),
        server_cert_pem: server.pem().into_bytes(),
        server_key_pem: server_key.serialize_pem().into_bytes(),
        client_cert_pem: client.pem().into_bytes(),
        client_key_pem: client_key.serialize_pem().into_bytes(),
        client_fingerprint: hex_lower(&Sha256::digest(client.der().as_ref())),
        client_no_org_cert_pem: client_no_org.pem().into_bytes(),
        client_no_org_key_pem: client_no_org_key.serialize_pem().into_bytes(),
        wrong_client_cert_pem: wrong_client.pem().into_bytes(),
        wrong_client_key_pem: wrong_client_key.serialize_pem().into_bytes(),
        wrong_key_pem: wrong_key.serialize_pem().into_bytes(),
    }
}

fn client_connector(
    ca_pem: &[u8],
    versions: &[&'static rustls::SupportedProtocolVersion],
    alpn: &[&[u8]],
    client_auth: Option<(&[u8], &[u8])>,
) -> TlsConnector {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    for item in CertificateDer::pem_slice_iter(ca_pem) {
        roots.add(item.unwrap()).unwrap();
    }
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots);
    let mut config = match client_auth {
        None => builder.with_no_client_auth(),
        Some((cert_pem, key_pem)) => {
            let certs: Vec<_> = CertificateDer::pem_slice_iter(cert_pem)
                .map(|r| r.unwrap())
                .collect();
            let key = PrivateKeyDer::from_pem_slice(key_pem).unwrap();
            builder.with_client_auth_cert(certs, key).unwrap()
        }
    };
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    TlsConnector::from(Arc::new(config))
}

#[test]
fn invalid_pem_inputs_are_rejected() {
    let pki = test_pki();
    struct Case<'a> {
        name: &'static str,
        cert: &'a [u8],
        key: &'a [u8],
        ca: Option<&'a [u8]>,
        auth: ClientAuth,
        want_err: &'static str,
    }
    let cases = [
        Case {
            name: "empty cert PEM",
            cert: b"",
            key: &pki.server_key_pem,
            ca: None,
            auth: ClientAuth::None,
            want_err: "contains no certificates",
        },
        Case {
            name: "invalid key PEM",
            cert: &pki.server_cert_pem,
            key: b"not a key",
            ca: None,
            auth: ClientAuth::None,
            want_err: "parsing TLS private key PEM",
        },
        Case {
            name: "mismatched cert and key",
            cert: &pki.server_cert_pem,
            key: &pki.wrong_key_pem,
            ca: None,
            auth: ClientAuth::None,
            want_err: "configuring TLS certificate and private key",
        },
        Case {
            name: "empty client CA bundle",
            cert: &pki.server_cert_pem,
            key: &pki.server_key_pem,
            ca: Some(b""),
            auth: ClientAuth::Required,
            want_err: "client CA bundle contains no certificates",
        },
    ];
    for case in cases {
        let err = format!(
            "{:#}",
            build_server_config_from_pem(
                case.cert,
                case.key,
                case.ca,
                case.auth,
                MinVersion::Tls12,
                &[],
            )
            .expect_err(case.name)
        );
        assert!(err.contains(case.want_err), "{}: err={err}", case.name);
    }
}

#[test]
fn serial_padding_strips_only_leading_sign_zero() {
    assert_eq!(hex_lower(strip_serial_padding(&[0x00, 0x8a, 0x12])), "8a12");
    assert_eq!(hex_lower(strip_serial_padding(&[0x01, 0x02])), "0102");
    assert_eq!(hex_lower(strip_serial_padding(&[0x00])), "00");
}

#[tokio::test(flavor = "current_thread")]
async fn handshakes_and_mtls_populate_tls_info() {
    let pki = test_pki();

    #[derive(Clone, Copy)]
    enum ClientCert {
        None,
        Valid,
        NoOrg,
        WrongCa,
    }

    struct Case {
        name: &'static str,
        server_min: MinVersion,
        server_auth: ClientAuth,
        server_alpn: &'static [&'static [u8]],
        client_tls12_only: bool,
        client_alpn: &'static [&'static [u8]],
        client_cert: ClientCert,
        want_ok: bool,
        want_version: &'static str,
        want_alpn: Option<&'static str>,
        want_serial: Option<&'static str>,
        want_org: Option<&'static str>,
        want_has_fingerprint: bool,
    }

    let cases = [
        Case {
            name: "TLS 1.3 with ALPN h2",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::None,
            server_alpn: &[b"h2", b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"h2", b"http/1.1"],
            client_cert: ClientCert::None,
            want_ok: true,
            want_version: "TLSv1.3",
            want_alpn: Some("h2"),
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "TLS 1.3 with ALPN http/1.1",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::None,
            server_alpn: &[b"h2", b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::None,
            want_ok: true,
            want_version: "TLSv1.3",
            want_alpn: Some("http/1.1"),
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "TLS 1.3 without client ALPN",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::None,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[],
            client_cert: ClientCert::None,
            want_ok: true,
            want_version: "TLSv1.3",
            want_alpn: None,
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "TLS 1.2 accepted when min_version is 1.2",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::None,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: true,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::None,
            want_ok: true,
            want_version: "TLSv1.2",
            want_alpn: Some("http/1.1"),
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "TLS 1.2 rejected when min_version is 1.3",
            server_min: MinVersion::Tls13,
            server_auth: ClientAuth::None,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: true,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::None,
            want_ok: false,
            want_version: "",
            want_alpn: None,
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "required mTLS accepts valid client cert",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::Required,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::Valid,
            want_ok: true,
            want_version: "TLSv1.3",
            want_alpn: Some("http/1.1"),
            want_serial: Some("8a12"),
            want_org: Some("Rapira Test Org"),
            want_has_fingerprint: true,
        },
        Case {
            name: "required mTLS accepts client cert without organization",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::Required,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::NoOrg,
            want_ok: true,
            want_version: "TLSv1.3",
            want_alpn: Some("http/1.1"),
            want_serial: Some("0a0b"),
            want_org: None,
            want_has_fingerprint: true,
        },
        Case {
            name: "required mTLS rejects missing client cert",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::Required,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::None,
            want_ok: false,
            want_version: "",
            want_alpn: None,
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "required mTLS rejects untrusted client cert",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::Required,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::WrongCa,
            want_ok: false,
            want_version: "",
            want_alpn: None,
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "optional mTLS accepts missing client cert",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::Optional,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::None,
            want_ok: true,
            want_version: "TLSv1.3",
            want_alpn: Some("http/1.1"),
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "optional mTLS accepts valid client cert",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::Optional,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::Valid,
            want_ok: true,
            want_version: "TLSv1.3",
            want_alpn: Some("http/1.1"),
            want_serial: Some("8a12"),
            want_org: Some("Rapira Test Org"),
            want_has_fingerprint: true,
        },
        Case {
            name: "optional mTLS rejects untrusted client cert",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::Optional,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::WrongCa,
            want_ok: false,
            want_version: "",
            want_alpn: None,
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
    ];

    for case in cases {
        let ca_bytes = if case.server_auth == ClientAuth::None {
            None
        } else {
            Some(pki.ca_pem.as_slice())
        };
        let server_cfg = build_server_config_from_pem(
            &pki.server_cert_pem,
            &pki.server_key_pem,
            ca_bytes,
            case.server_auth,
            case.server_min,
            case.server_alpn,
        )
        .expect(case.name);
        let acceptor = TlsAcceptor {
            inner: tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg)),
            handshake_timeout: Duration::from_secs(5),
        };
        let versions: &[&'static rustls::SupportedProtocolVersion] = if case.client_tls12_only {
            &[&rustls::version::TLS12]
        } else {
            &[&rustls::version::TLS13]
        };
        let client_auth = match case.client_cert {
            ClientCert::None => None,
            ClientCert::Valid => Some((
                pki.client_cert_pem.as_slice(),
                pki.client_key_pem.as_slice(),
            )),
            ClientCert::NoOrg => Some((
                pki.client_no_org_cert_pem.as_slice(),
                pki.client_no_org_key_pem.as_slice(),
            )),
            ClientCert::WrongCa => Some((
                pki.wrong_client_cert_pem.as_slice(),
                pki.wrong_client_key_pem.as_slice(),
            )),
        };
        let connector = client_connector(&pki.ca_pem, versions, case.client_alpn, client_auth);
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let (mut tls, info) = acceptor.accept(server_io).await?;
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await?;
            tls.write_all(b"pong").await?;
            tls.flush().await?;
            Ok::<_, io::Error>(info)
        });
        let sni = ServerName::try_from("localhost").unwrap();
        let client_res = async {
            let mut tls = connector.connect(sni, client_io).await?;
            tls.write_all(b"ping").await?;
            tls.flush().await?;
            let mut reply = [0u8; 4];
            tls.read_exact(&mut reply).await?;
            assert_eq!(&reply, b"pong");
            Ok::<_, io::Error>(())
        }
        .await;
        let server_res = server_task.await.unwrap();
        if case.want_ok {
            client_res.expect(case.name);
            let info = server_res.expect(case.name);
            assert_eq!(info.version, case.want_version, "{}", case.name);
            assert!(
                info.cipher.starts_with("TLS_"),
                "{}: cipher={}",
                case.name,
                info.cipher
            );
            assert_eq!(
                info.negotiated_protocol.as_deref(),
                case.want_alpn,
                "{}",
                case.name
            );
            assert_eq!(
                info.requested_server_name.as_deref(),
                Some("localhost"),
                "{}",
                case.name
            );
            assert_eq!(
                info.cert_serial.as_deref(),
                case.want_serial,
                "{}",
                case.name
            );
            assert_eq!(
                info.cert_organization.as_deref(),
                case.want_org,
                "{}",
                case.name
            );
            if case.want_has_fingerprint {
                assert!(
                    info.cert_fingerprint
                        .as_ref()
                        .is_some_and(|fp| fp.len() == 64),
                    "{}: fp={:?}",
                    case.name,
                    info.cert_fingerprint
                );
                if matches!(case.client_cert, ClientCert::Valid) {
                    assert_eq!(
                        info.cert_fingerprint.as_deref(),
                        Some(pki.client_fingerprint.as_str()),
                        "{}",
                        case.name
                    );
                }
            } else {
                assert_eq!(info.cert_fingerprint, None, "{}", case.name);
            }
        } else {
            assert!(
                client_res.is_err() || server_res.is_err(),
                "{}: expected failure",
                case.name
            );
        }
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn handshake_timeout_aborts_stalled_peer() {
    let pki = test_pki();
    let server_cfg = build_server_config_from_pem(
        &pki.server_cert_pem,
        &pki.server_key_pem,
        None,
        ClientAuth::None,
        MinVersion::Tls12,
        &[b"http/1.1"],
    )
    .unwrap();
    let acceptor = TlsAcceptor {
        inner: tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg)),
        handshake_timeout: Duration::from_secs(2),
    };
    let (server_io, _client_io) = tokio::io::duplex(1024);
    let err = match acceptor.accept(server_io).await {
        Ok(_) => panic!("expected handshake timeout"),
        Err(err) => err,
    };
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}
