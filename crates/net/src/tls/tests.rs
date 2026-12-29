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
            name: "missing cert rejected with qualified key",
            toml: "key = \"s.key\"\n",
            unix: false,
            want: None,
            want_err: Some("http.tls.cert is required"),
        },
        Case {
            name: "missing key rejected with qualified key",
            toml: "cert = \"s.pem\"\n",
            unix: false,
            want: None,
            want_err: Some("http.tls.key is required"),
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

struct PemIdentity<'a> {
    cert: &'a [u8],
    key: &'a [u8],
}

struct TestPki {
    ca_bundle_pem: Vec<u8>,
    server_chain_pem: Vec<u8>,
    server_key_pem: Vec<u8>,
    client_chain_pem: Vec<u8>,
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

fn make_intermediate(
    name: &str,
    org: &str,
    issuer: &Issuer<'_, KeyPair>,
) -> (rcgen::Certificate, CertificateParams, KeyPair) {
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.distinguished_name.push(DnType::CommonName, name);
    params
        .distinguished_name
        .push(DnType::OrganizationName, org);
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, issuer).unwrap();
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
    let (extra_ca, _, _) = make_ca("Extra Unused CA");
    let (ca, ca_params, ca_key) = make_ca("Rapira Test CA");
    let ca_issuer = Issuer::new(ca_params, ca_key);
    let (inter, inter_params, inter_key) =
        make_intermediate("Rapira Inter CA", "Intermediate Org", &ca_issuer);
    let inter_issuer = Issuer::new(inter_params, inter_key);

    let (server, server_key) = make_leaf(
        &inter_issuer,
        vec!["localhost".to_owned()],
        vec![0x01, 0x02],
        Some("Server Org"),
    );
    let (client, client_key) = make_leaf(
        &inter_issuer,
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

    let mut ca_bundle_pem = extra_ca.pem().into_bytes();
    ca_bundle_pem.extend_from_slice(ca.pem().as_bytes());

    let mut server_chain_pem = server.pem().into_bytes();
    server_chain_pem.extend_from_slice(inter.pem().as_bytes());

    let mut client_chain_pem = client.pem().into_bytes();
    client_chain_pem.extend_from_slice(inter.pem().as_bytes());

    TestPki {
        ca_bundle_pem,
        server_chain_pem,
        server_key_pem: server_key.serialize_pem().into_bytes(),
        client_chain_pem,
        client_key_pem: client_key.serialize_pem().into_bytes(),
        client_fingerprint: hex_lower(&Sha256::digest(client.der().as_ref())),
        client_no_org_cert_pem: client_no_org.pem().into_bytes(),
        client_no_org_key_pem: client_no_org_key.serialize_pem().into_bytes(),
        wrong_client_cert_pem: wrong_client.pem().into_bytes(),
        wrong_client_key_pem: wrong_client_key.serialize_pem().into_bytes(),
        wrong_key_pem: wrong_key.serialize_pem().into_bytes(),
    }
}

fn der_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + value.len());
    out.push(tag);
    match value.len() {
        len @ 0..=127 => out.push(len as u8),
        len @ 128..=255 => out.extend_from_slice(&[0x81, len as u8]),
        len => {
            out.push(0x82);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        }
    }
    out.extend_from_slice(value);
    out
}

fn cert_with_two_orgs(first: &str, second: &str) -> Vec<u8> {
    let alg_id = der_tlv(
        0x30,
        &[
            der_tlv(
                0x06,
                &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b],
            ),
            der_tlv(0x05, &[]),
        ]
        .concat(),
    );
    let org_rdn = |val: &str| {
        let atv = der_tlv(
            0x30,
            &[
                der_tlv(0x06, &[0x55, 0x04, 0x0a]),
                der_tlv(0x0c, val.as_bytes()),
            ]
            .concat(),
        );
        der_tlv(0x31, &atv)
    };
    let subject = der_tlv(0x30, &[org_rdn(first), org_rdn(second)].concat());
    let validity = der_tlv(
        0x30,
        &[
            der_tlv(0x17, b"260101000000Z"),
            der_tlv(0x17, b"270101000000Z"),
        ]
        .concat(),
    );
    let spki = der_tlv(
        0x30,
        &[alg_id.clone(), der_tlv(0x03, &[0x00, 0x00])].concat(),
    );
    let tbs = der_tlv(
        0x30,
        &[
            der_tlv(0xa0, &der_tlv(0x02, &[0x02])),
            der_tlv(0x02, &[0x0c]),
            alg_id.clone(),
            der_tlv(0x30, &[]),
            validity,
            subject,
            spki,
        ]
        .concat(),
    );
    der_tlv(0x30, &[tbs, alg_id, der_tlv(0x03, &[0x00, 0x00])].concat())
}

fn client_connector(
    ca_pem: &[u8],
    versions: &[&'static rustls::SupportedProtocolVersion],
    alpn: &[&[u8]],
    client_auth: Option<PemIdentity<'_>>,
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
        Some(identity) => {
            let certs: Vec<_> = CertificateDer::pem_slice_iter(identity.cert)
                .map(|r| r.unwrap())
                .collect();
            let key = PrivateKeyDer::from_pem_slice(identity.key).unwrap();
            builder.with_client_auth_cert(certs, key).unwrap()
        }
    };
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    TlsConnector::from(Arc::new(config))
}

#[test]
fn invalid_pem_inputs_are_rejected_without_leaking_key_bytes() {
    let pki = test_pki();
    let single_line_secret = b"-----BEGIN PRIVATE KEY-----SECRET_KEY_MATERIAL_DO_NOT_LEAK";
    let unclosed_secret = b"-----BEGIN PRIVATE KEY-----\nSECRET_BODY_DO_NOT_LEAK";

    struct Case<'a> {
        name: &'static str,
        cert: &'a [u8],
        key: &'a [u8],
        ca: Option<&'a [u8]>,
        auth: ClientAuth,
        want_err: &'static str,
        exact: bool,
    }
    let cases = [
        Case {
            name: "empty cert PEM",
            cert: b"",
            key: &pki.server_key_pem,
            ca: None,
            auth: ClientAuth::None,
            want_err: "TLS certificate file contains no certificates",
            exact: true,
        },
        Case {
            name: "corrupt cert PEM",
            cert: b"-----BEGIN CERTIFICATE-----\n!!!bad!!!\n-----END CERTIFICATE-----\n",
            key: &pki.server_key_pem,
            ca: None,
            auth: ClientAuth::None,
            want_err: "parsing TLS certificate PEM: invalid base64 payload",
            exact: true,
        },
        Case {
            name: "invalid key PEM",
            cert: &pki.server_chain_pem,
            key: b"not a key",
            ca: None,
            auth: ClientAuth::None,
            want_err: "parsing TLS private key PEM: no PEM items found",
            exact: true,
        },
        Case {
            name: "single-line key does not leak secret in illegal section start error",
            cert: &pki.server_chain_pem,
            key: single_line_secret,
            ca: None,
            auth: ClientAuth::None,
            want_err: "parsing TLS private key PEM: illegal PEM section start",
            exact: true,
        },
        Case {
            name: "unclosed key section does not leak body or marker",
            cert: &pki.server_chain_pem,
            key: unclosed_secret,
            ca: None,
            auth: ClientAuth::None,
            want_err: "parsing TLS private key PEM: missing PEM section end marker",
            exact: true,
        },
        Case {
            name: "mismatched cert and key",
            cert: &pki.server_chain_pem,
            key: &pki.wrong_key_pem,
            ca: None,
            auth: ClientAuth::None,
            want_err: "configuring TLS certificate and private key",
            exact: false,
        },
        Case {
            name: "empty client CA bundle",
            cert: &pki.server_chain_pem,
            key: &pki.server_key_pem,
            ca: Some(b""),
            auth: ClientAuth::Required,
            want_err: "client CA bundle contains no certificates",
            exact: true,
        },
        Case {
            name: "corrupt client CA PEM",
            cert: &pki.server_chain_pem,
            key: &pki.server_key_pem,
            ca: Some(b"-----BEGIN CERTIFICATE-----\n!!!bad!!!\n-----END CERTIFICATE-----\n"),
            auth: ClientAuth::Required,
            want_err: "parsing client CA PEM: invalid base64 payload",
            exact: true,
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
        if case.exact {
            assert_eq!(err, case.want_err, "{}", case.name);
        } else {
            assert!(err.contains(case.want_err), "{}: err={err}", case.name);
        }
    }
}

#[test]
fn serial_padding_and_client_cert_metadata_edge_cases() {
    let serial_cases: &[(&[u8], &str)] = &[
        (&[0x00, 0x8a, 0x12], "8a12"),
        (&[0x00, 0x00, 0x8a, 0x12], "8a12"),
        (&[0x00, 0x00, 0x00], "00"),
        (&[0x00, 0x01], "01"),
        (&[0x01, 0x02], "0102"),
        (&[0x00], "00"),
        (&[], ""),
    ];
    for &(raw, want) in serial_cases {
        assert_eq!(hex_lower(strip_serial_padding(raw)), want, "raw={raw:?}");
    }

    let bad_der = b"not a valid der certificate";
    let bad = extract_client_cert_info(bad_der);
    assert_eq!(bad.serial, None);
    assert_eq!(bad.organization, None);
    assert_eq!(
        bad.fingerprint.as_deref(),
        Some(hex_lower(&Sha256::digest(bad_der)).as_str())
    );

    let empty_first_der = cert_with_two_orgs("", "Second Org");
    let (_, parsed) = parse_x509_certificate(&empty_first_der).expect("parse minimal X.509 DER");
    assert_eq!(
        parsed.subject().iter_organization().count(),
        2,
        "fixture must contain two separate Organization RDNs"
    );
    let empty_first = extract_client_cert_info(&empty_first_der);
    assert_eq!(empty_first.serial.as_deref(), Some("0c"));
    assert_eq!(empty_first.organization.as_deref(), Some("Second Org"));
    assert_eq!(
        empty_first.fingerprint.as_deref(),
        Some(hex_lower(&Sha256::digest(&empty_first_der)).as_str())
    );
}

#[tokio::test(flavor = "current_thread")]
async fn handshakes_and_mtls_populate_tls_info() {
    let pki = test_pki();

    #[derive(Clone, Copy)]
    enum ClientCert {
        None,
        ValidChain,
        NoOrg,
        WrongCa,
    }

    #[derive(Clone, Copy)]
    enum RejectCause {
        Version,
        MissingCert,
        InvalidCert,
    }

    struct Case {
        name: &'static str,
        server_min: MinVersion,
        server_auth: ClientAuth,
        server_alpn: &'static [&'static [u8]],
        client_tls12_only: bool,
        client_alpn: &'static [&'static [u8]],
        client_cert: ClientCert,
        reject: Option<RejectCause>,
        want_version: &'static str,
        want_alpn: Option<&'static str>,
        want_serial: Option<&'static str>,
        want_org: Option<&'static str>,
        want_has_fingerprint: bool,
    }

    let cases = [
        Case {
            name: "TLS 1.3 with ALPN h2 over intermediate server chain",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::None,
            server_alpn: &[b"h2", b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"h2", b"http/1.1"],
            client_cert: ClientCert::None,
            reject: None,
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
            reject: None,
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
            reject: None,
            want_version: "TLSv1.3",
            want_alpn: None,
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "non-UTF-8 ALPN maps to None",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::None,
            server_alpn: &[&[0xff, 0xfe]],
            client_tls12_only: false,
            client_alpn: &[&[0xff, 0xfe]],
            client_cert: ClientCert::None,
            reject: None,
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
            reject: None,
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
            reject: Some(RejectCause::Version),
            want_version: "",
            want_alpn: None,
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "required mTLS reads leaf metadata from intermediate chain",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::Required,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::ValidChain,
            reject: None,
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
            reject: None,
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
            reject: Some(RejectCause::MissingCert),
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
            reject: Some(RejectCause::InvalidCert),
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
            reject: None,
            want_version: "TLSv1.3",
            want_alpn: Some("http/1.1"),
            want_serial: None,
            want_org: None,
            want_has_fingerprint: false,
        },
        Case {
            name: "optional mTLS accepts valid client chain",
            server_min: MinVersion::Tls12,
            server_auth: ClientAuth::Optional,
            server_alpn: &[b"http/1.1"],
            client_tls12_only: false,
            client_alpn: &[b"http/1.1"],
            client_cert: ClientCert::ValidChain,
            reject: None,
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
            reject: Some(RejectCause::InvalidCert),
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
            Some(pki.ca_bundle_pem.as_slice())
        };
        let server_cfg = build_server_config_from_pem(
            &pki.server_chain_pem,
            &pki.server_key_pem,
            ca_bytes,
            case.server_auth,
            case.server_min,
            case.server_alpn,
        )
        .expect(case.name);
        assert!(
            server_cfg.ticketer.enabled(),
            "{}: stateless session ticketer must be enabled",
            case.name
        );
        assert!(
            !server_cfg.session_storage.can_cache(),
            "{}: stateful session mutex cache must be disabled",
            case.name
        );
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
            ClientCert::ValidChain => Some(PemIdentity {
                cert: &pki.client_chain_pem,
                key: &pki.client_key_pem,
            }),
            ClientCert::NoOrg => Some(PemIdentity {
                cert: &pki.client_no_org_cert_pem,
                key: &pki.client_no_org_key_pem,
            }),
            ClientCert::WrongCa => Some(PemIdentity {
                cert: &pki.wrong_client_cert_pem,
                key: &pki.wrong_client_key_pem,
            }),
        };
        let connector =
            client_connector(&pki.ca_bundle_pem, versions, case.client_alpn, client_auth);
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let (mut tls, info) = match acceptor.accept(server_io).await {
                Ok(pair) => pair,
                Err(err) => return (Err(err), Ok(())),
            };
            let io_res = async {
                let mut buf = [0u8; 4];
                tls.read_exact(&mut buf).await?;
                tls.write_all(b"pong").await?;
                tls.flush().await?;
                Ok::<_, io::Error>(())
            }
            .await;
            (Ok(info), io_res)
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
        let (accept_res, server_io_res) = server_task.await.unwrap();
        match case.reject {
            None => {
                client_res.expect(case.name);
                server_io_res.expect(case.name);
                let info = accept_res.expect(case.name);
                assert_eq!(info.version, case.want_version, "{}", case.name);
                assert!(
                    info.cipher.is_some_and(|c| c.starts_with("TLS_")),
                    "{}: cipher={:?}",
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
                    if matches!(case.client_cert, ClientCert::ValidChain) {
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
            }
            Some(cause) => {
                assert!(client_res.is_err(), "{}: client must fail", case.name);
                let err = match accept_res {
                    Ok(_) => panic!("{}: server unexpectedly accepted handshake", case.name),
                    Err(err) => err,
                };
                assert_eq!(
                    err.kind(),
                    io::ErrorKind::InvalidData,
                    "{}: {err}",
                    case.name
                );
                let rustls_err = err
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<rustls::Error>())
                    .unwrap_or_else(|| {
                        panic!("{}: expected rustls::Error, got {err:?}", case.name)
                    });
                match cause {
                    RejectCause::Version => assert!(
                        matches!(
                            rustls_err,
                            rustls::Error::PeerIncompatible(_) | rustls::Error::InvalidMessage(_)
                        ),
                        "{}: unexpected error {rustls_err:?}",
                        case.name
                    ),
                    RejectCause::MissingCert => assert!(
                        matches!(rustls_err, rustls::Error::NoCertificatesPresented),
                        "{}: unexpected error {rustls_err:?}",
                        case.name
                    ),
                    RejectCause::InvalidCert => assert!(
                        matches!(rustls_err, rustls::Error::InvalidCertificate(_)),
                        "{}: unexpected error {rustls_err:?}",
                        case.name
                    ),
                }
            }
        }
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn handshake_timeout_aborts_stalled_peer() {
    let pki = test_pki();
    let server_cfg = build_server_config_from_pem(
        &pki.server_chain_pem,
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

#[tokio::test(flavor = "current_thread")]
async fn build_quic_server_config_forces_tls13_and_disables_zero_rtt() {
    let pki = test_pki();
    let config = build_quic_server_config_from_pem(
        &pki.server_chain_pem,
        &pki.server_key_pem,
        Some(&pki.ca_bundle_pem),
        ClientAuth::Optional,
        &[b"h3"],
    )
    .unwrap();
    assert_eq!(config.max_early_data_size, 0);
    assert_eq!(config.alpn_protocols, vec![b"h3".to_vec()]);
    assert!(config.ticketer.enabled());
    assert!(!config.session_storage.can_cache());

    let acceptor = TlsAcceptor {
        inner: tokio_rustls::TlsAcceptor::from(Arc::new(config)),
        handshake_timeout: Duration::from_secs(5),
    };

    // TLS 1.2 client must be rejected.
    let (server_12, client_12) = tokio::io::duplex(64 * 1024);
    let conn_12 = client_connector(
        &pki.ca_bundle_pem,
        &[&rustls::version::TLS12],
        &[b"h3"],
        None,
    );
    let accept_12 = acceptor.clone();
    let server_task_12 = tokio::spawn(async move { accept_12.accept(server_12).await });
    let sni_12 = ServerName::try_from("localhost").unwrap();
    let client_res_12 = conn_12.connect(sni_12, client_12).await;
    assert!(client_res_12.is_err(), "TLS 1.2 client must be rejected");
    let server_err = match server_task_12.await.unwrap() {
        Ok(_) => panic!("QUIC config unexpectedly accepted TLS 1.2"),
        Err(err) => err,
    };
    assert_eq!(server_err.kind(), io::ErrorKind::InvalidData);
    let rustls_err = server_err
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
        .unwrap_or_else(|| panic!("expected rustls::Error, got {server_err:?}"));
    assert!(
        matches!(
            rustls_err,
            rustls::Error::PeerIncompatible(_) | rustls::Error::InvalidMessage(_)
        ),
        "unexpected TLS 1.2 rejection error: {rustls_err:?}"
    );

    // TLS 1.3 client with h3 ALPN must be accepted.
    let (server_13, client_13) = tokio::io::duplex(64 * 1024);
    let conn_13 = client_connector(
        &pki.ca_bundle_pem,
        &[&rustls::version::TLS13],
        &[b"h3"],
        None,
    );
    let server_task_13 = tokio::spawn(async move {
        let (mut tls, info) = acceptor.accept(server_13).await?;
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf).await?;
        tls.write_all(b"pong").await?;
        tls.flush().await?;
        Ok::<_, io::Error>(info)
    });
    let sni_13 = ServerName::try_from("localhost").unwrap();
    let mut tls_13 = conn_13.connect(sni_13, client_13).await.unwrap();
    tls_13.write_all(b"ping").await.unwrap();
    tls_13.flush().await.unwrap();
    let mut reply = [0u8; 4];
    tls_13.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"pong");
    let info = server_task_13.await.unwrap().unwrap();
    assert_eq!(info.version, "TLSv1.3");
    assert_eq!(info.negotiated_protocol.as_deref(), Some("h3"));
}

#[test]
fn quic_tls_info_extracts_metadata_with_null_cipher() {
    let pki = test_pki();
    let leaf_der = CertificateDer::pem_slice_iter(&pki.client_chain_pem)
        .next()
        .unwrap()
        .unwrap();

    let with_cert = quic_tls_info(
        Some(b"h3"),
        Some("example.test".to_owned()),
        Some(leaf_der.as_ref()),
    );
    assert_eq!(with_cert.version, "TLSv1.3");
    assert_eq!(with_cert.cipher, None);
    assert_eq!(with_cert.negotiated_protocol.as_deref(), Some("h3"));
    assert_eq!(
        with_cert.requested_server_name.as_deref(),
        Some("example.test")
    );
    assert_eq!(with_cert.cert_serial.as_deref(), Some("8a12"));
    assert_eq!(
        with_cert.cert_organization.as_deref(),
        Some("Rapira Test Org")
    );
    assert_eq!(
        with_cert.cert_fingerprint.as_deref(),
        Some(pki.client_fingerprint.as_str())
    );

    let without_cert = quic_tls_info(Some(&[0xff, 0xfe]), None, None);
    assert_eq!(without_cert.version, "TLSv1.3");
    assert_eq!(without_cert.cipher, None);
    assert_eq!(without_cert.negotiated_protocol, None);
    assert_eq!(without_cert.requested_server_name, None);
    assert_eq!(without_cert.cert_serial, None);
    assert_eq!(without_cert.cert_organization, None);
    assert_eq!(without_cert.cert_fingerprint, None);
}
