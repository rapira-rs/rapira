//! Shared TLS acceptor and handshake metadata extraction for HTTP and gRPC listeners.

pub mod config;

#[cfg(test)]
mod tests;

use std::fmt::Write as _;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rustls::pki_types::pem::{Error as PemError, PemObject};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{CipherSuite, ProtocolVersion, RootCertStore, ServerConfig, ServerConnection};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::server::TlsStream;
use x509_parser::parse_x509_certificate;

pub use config::{ClientAuth, MinVersion, Section, Settings, parse};

/// TLS handshake and client certificate metadata settled for one connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsInfo {
    pub version: &'static str,
    pub cipher: Option<&'static str>,
    pub negotiated_protocol: Option<String>,
    pub requested_server_name: Option<String>,
    pub cert_serial: Option<String>,
    pub cert_organization: Option<String>,
    pub cert_fingerprint: Option<String>,
}

/// Shared TLS acceptor with a bounded handshake timeout.
#[derive(Clone)]
pub struct TlsAcceptor {
    inner: tokio_rustls::TlsAcceptor,
    handshake_timeout: Duration,
}

impl TlsAcceptor {
    /// Loads PEM files and builds a TLS acceptor offering `alpn` protocols.
    pub fn from_settings(settings: &Settings, alpn: &[&[u8]]) -> Result<Self> {
        let server_config = build_server_config(settings, alpn)?;
        Ok(Self {
            inner: tokio_rustls::TlsAcceptor::from(Arc::new(server_config)),
            handshake_timeout: settings.handshake_timeout,
        })
    }

    /// Returns the configured TLS handshake timeout.
    pub fn handshake_timeout(&self) -> Duration {
        self.handshake_timeout
    }

    /// Accepts one TLS connection within the configured handshake timeout.
    pub async fn accept<S>(&self, stream: S) -> io::Result<(TlsStream<S>, Arc<TlsInfo>)>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let tls_stream = tokio::time::timeout(self.handshake_timeout, self.inner.accept(stream))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out"))??;
        let info = Arc::new(extract_tls_info(tls_stream.get_ref().1));
        Ok((tls_stream, info))
    }
}

/// Formats `PemError` without interpolating raw input bytes (`line` or `end_marker`).
fn describe_pem_error(err: PemError) -> String {
    match err {
        PemError::NoItemsFound => "no PEM items found".to_owned(),
        PemError::MissingSectionEnd { .. } => "missing PEM section end marker".to_owned(),
        PemError::IllegalSectionStart { .. } => "illegal PEM section start".to_owned(),
        PemError::Base64Decode(_) => "invalid base64 payload".to_owned(),
        PemError::Io(io_err) => format!("I/O error ({})", io_err.kind()),
        PemError::SectionTooLarge => "PEM section exceeds maximum allowed size".to_owned(),
        _ => "invalid PEM format".to_owned(),
    }
}

pub(crate) fn build_server_config(settings: &Settings, alpn: &[&[u8]]) -> Result<ServerConfig> {
    let pem = read_pem_files(settings)?;
    build_server_config_from_pem(
        &pem.cert,
        &pem.key,
        pem.client_ca.as_deref(),
        settings.client_auth,
        settings.min_version,
        alpn,
    )
}

/// Loads PEM files and builds a TLS 1.3 server config for QUIC with 0-RTT disabled.
pub fn build_quic_server_config(settings: &Settings, alpn: &[&[u8]]) -> Result<ServerConfig> {
    let pem = read_pem_files(settings)?;
    build_quic_server_config_from_pem(
        &pem.cert,
        &pem.key,
        pem.client_ca.as_deref(),
        settings.client_auth,
        alpn,
    )
}

pub(crate) fn build_quic_server_config_from_pem(
    cert_bytes: &[u8],
    key_bytes: &[u8],
    ca_bytes: Option<&[u8]>,
    client_auth: ClientAuth,
    alpn: &[&[u8]],
) -> Result<ServerConfig> {
    let mut config = build_server_config_from_pem(
        cert_bytes,
        key_bytes,
        ca_bytes,
        client_auth,
        MinVersion::Tls13,
        alpn,
    )?;
    // rustls::quic::ServerConnection::new rejects any max_early_data_size other than 0 or u32::MAX.
    config.max_early_data_size = 0;
    Ok(config)
}

/// Extracts the leaf certificate DER bytes from a `quinn::Connection::peer_identity()` value.
pub fn quic_peer_leaf_der(peer_identity: Box<dyn std::any::Any>) -> Option<Vec<u8>> {
    let mut certs = peer_identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .ok()?;
    if certs.is_empty() {
        return None;
    }
    Some(certs.swap_remove(0).to_vec())
}

/// Builds `TlsInfo` for an established QUIC TLS 1.3 connection whose cipher suite is not exposed.
pub fn quic_tls_info(
    negotiated_protocol: Option<&[u8]>,
    requested_server_name: Option<String>,
    peer_leaf_der: Option<&[u8]>,
) -> TlsInfo {
    let negotiated_protocol = negotiated_protocol
        .and_then(|p| std::str::from_utf8(p).ok())
        .map(ToOwned::to_owned);
    let cert = peer_leaf_der.map_or_default(extract_client_cert_info);
    TlsInfo {
        version: "TLSv1.3",
        cipher: None,
        negotiated_protocol,
        requested_server_name,
        cert_serial: cert.serial,
        cert_organization: cert.organization,
        cert_fingerprint: cert.fingerprint,
    }
}

struct PemFiles {
    cert: Vec<u8>,
    key: Vec<u8>,
    client_ca: Option<Vec<u8>>,
}

fn read_pem_files(settings: &Settings) -> Result<PemFiles> {
    let client_ca = settings
        .client_ca
        .as_deref()
        .map(|ca_path| {
            std::fs::read(ca_path)
                .with_context(|| format!("reading client CA bundle {}", ca_path.display()))
        })
        .transpose()?;
    let cert = std::fs::read(&settings.cert)
        .with_context(|| format!("reading TLS certificate {}", settings.cert.display()))?;
    let key = std::fs::read(&settings.key)
        .with_context(|| format!("reading TLS private key {}", settings.key.display()))?;
    Ok(PemFiles {
        cert,
        key,
        client_ca,
    })
}

pub(crate) fn build_server_config_from_pem(
    cert_bytes: &[u8],
    key_bytes: &[u8],
    ca_bytes: Option<&[u8]>,
    client_auth: ClientAuth,
    min_version: MinVersion,
    alpn: &[&[u8]],
) -> Result<ServerConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let versions = match min_version {
        MinVersion::Tls12 => &[&rustls::version::TLS13, &rustls::version::TLS12][..],
        MinVersion::Tls13 => &[&rustls::version::TLS13][..],
    };

    let builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(versions)
        .context("configuring TLS protocol versions")?;

    let builder = match client_auth {
        ClientAuth::None => builder.with_no_client_auth(),
        ClientAuth::Required | ClientAuth::Optional => {
            let ca_bytes =
                ca_bytes.expect("client_ca is required for optional or required client_auth");
            let mut roots = RootCertStore::empty();
            let mut count = 0usize;
            for item in CertificateDer::pem_slice_iter(ca_bytes) {
                let cert = match item {
                    Ok(cert) => cert,
                    Err(err) => bail!("parsing client CA PEM: {}", describe_pem_error(err)),
                };
                roots.add(cert).context("adding client CA cert")?;
                count += 1;
            }
            ensure!(count > 0, "client CA bundle contains no certificates");
            let verifier_builder =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider);
            let verifier = match client_auth {
                ClientAuth::Required => verifier_builder.build(),
                ClientAuth::Optional => verifier_builder.allow_unauthenticated().build(),
                ClientAuth::None => unreachable!(),
            }
            .context("building client certificate verifier")?;
            builder.with_client_cert_verifier(verifier)
        }
    };

    let mut certs = Vec::new();
    for item in CertificateDer::pem_slice_iter(cert_bytes) {
        match item {
            Ok(cert) => certs.push(cert),
            Err(err) => bail!("parsing TLS certificate PEM: {}", describe_pem_error(err)),
        }
    }
    ensure!(
        !certs.is_empty(),
        "TLS certificate file contains no certificates"
    );

    let key = match PrivateKeyDer::from_pem_slice(key_bytes) {
        Ok(key) => key,
        Err(err) => bail!("parsing TLS private key PEM: {}", describe_pem_error(err)),
    };

    let mut config = builder
        .with_single_cert(certs, key)
        .context("configuring TLS certificate and private key")?;
    config.ticketer =
        rustls::crypto::aws_lc_rs::Ticketer::new().context("creating TLS session ticketer")?;
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok(config)
}

fn map_version(version: ProtocolVersion) -> &'static str {
    match version {
        ProtocolVersion::TLSv1_3 => "TLSv1.3",
        ProtocolVersion::TLSv1_2 => "TLSv1.2",
        _ => "unknown",
    }
}

/// Maps rustls cipher suites to IANA names.
/// `rustls` prefixes TLS 1.3 enum names with `TLS13_` instead of `TLS_`.
fn map_cipher(suite: CipherSuite) -> &'static str {
    match suite {
        CipherSuite::TLS13_AES_128_GCM_SHA256 => "TLS_AES_128_GCM_SHA256",
        CipherSuite::TLS13_AES_256_GCM_SHA384 => "TLS_AES_256_GCM_SHA384",
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => "TLS_CHACHA20_POLY1305_SHA256",
        CipherSuite::TLS13_AES_128_CCM_SHA256 => "TLS_AES_128_CCM_SHA256",
        CipherSuite::TLS13_AES_128_CCM_8_SHA256 => "TLS_AES_128_CCM_8_SHA256",
        other => other.as_str().unwrap_or("unknown"),
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn strip_serial_padding(mut raw: &[u8]) -> &[u8] {
    while raw.len() > 1 && raw[0] == 0x00 {
        raw = &raw[1..];
    }
    raw
}

#[derive(Default)]
struct ClientCertMeta {
    serial: Option<String>,
    organization: Option<String>,
    fingerprint: Option<String>,
}

fn extract_client_cert_info(der: &[u8]) -> ClientCertMeta {
    let fingerprint = Some(hex_lower(&Sha256::digest(der)));
    let Ok((_, cert)) = parse_x509_certificate(der) else {
        return ClientCertMeta {
            serial: None,
            organization: None,
            fingerprint,
        };
    };
    let serial = Some(hex_lower(strip_serial_padding(cert.raw_serial())));
    let organization = cert
        .subject()
        .iter_organization()
        .find_map(|attr| attr.as_str().ok().filter(|s| !s.is_empty()))
        .map(ToOwned::to_owned);
    ClientCertMeta {
        serial,
        organization,
        fingerprint,
    }
}

fn extract_tls_info(conn: &ServerConnection) -> TlsInfo {
    let version = conn.protocol_version().map_or("unknown", map_version);
    let cipher = conn
        .negotiated_cipher_suite()
        .map(|s| map_cipher(s.suite()));
    let negotiated_protocol = conn
        .alpn_protocol()
        .and_then(|p| std::str::from_utf8(p).ok())
        .map(ToOwned::to_owned);
    let requested_server_name = conn.server_name().map(ToOwned::to_owned);
    let cert = conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map_or_default(|leaf| extract_client_cert_info(leaf.as_ref()));

    TlsInfo {
        version,
        cipher,
        negotiated_protocol,
        requested_server_name,
        cert_serial: cert.serial,
        cert_organization: cert.organization,
        cert_fingerprint: cert.fingerprint,
    }
}
