//! Shared X.509 certificate generation and TOML helpers for TLS E2E tests.

use std::fmt::Write as _;
use std::path::Path;

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SerialNumber,
};
use sha2::{Digest, Sha256};

pub fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

pub struct TestCa {
    pub cert: Certificate,
    pub params: CertificateParams,
    pub key: KeyPair,
}

fn ca_params(cn: &str, constraints: BasicConstraints) -> CertificateParams {
    let mut params = CertificateParams::new(Vec::new()).expect("CA params");
    params.is_ca = IsCa::Ca(constraints);
    params.distinguished_name.push(DnType::CommonName, cn);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params
}

pub fn make_ca(cn: &str, constraints: BasicConstraints) -> TestCa {
    let params = ca_params(cn, constraints);
    let key = KeyPair::generate().expect("CA key");
    let cert = params.self_signed(&key).expect("CA cert");
    TestCa { cert, params, key }
}

pub fn make_signed_ca(
    cn: &str,
    constraints: BasicConstraints,
    issuer: &Issuer<'_, KeyPair>,
) -> TestCa {
    let params = ca_params(cn, constraints);
    let key = KeyPair::generate().expect("intermediate CA key");
    let cert = params
        .signed_by(&key, issuer)
        .expect("intermediate CA cert");
    TestCa { cert, params, key }
}

pub fn make_leaf(
    issuer: &Issuer<'_, KeyPair>,
    sans: Vec<String>,
    serial: &[u8],
    org: Option<&str>,
    eku: Option<ExtendedKeyUsagePurpose>,
) -> (Certificate, KeyPair) {
    let mut params = CertificateParams::new(sans).expect("leaf params");
    params.is_ca = IsCa::NoCa;
    params.serial_number = Some(SerialNumber::from_slice(serial));
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    if let Some(eku) = eku {
        params.extended_key_usages = vec![eku];
    }
    if let Some(org) = org {
        params
            .distinguished_name
            .push(DnType::OrganizationName, org);
    }
    let key = KeyPair::generate().expect("leaf key");
    let cert = params.signed_by(&key, issuer).expect("leaf cert");
    (cert, key)
}

pub fn http_tls_extra(cert: &Path, key: &Path, extra: &str) -> String {
    format!("[http.tls]\ncert = {cert:?}\nkey = {key:?}\n{extra}")
}
