//! Shared TLS configuration parsing and startup file validation for HTTP and gRPC listeners.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rapira_config::{ListenAddr, nonzero_timeout, opt_path};
use serde::Deserialize;

/// Default TLS handshake timeout in seconds.
const DEFAULT_HANDSHAKE_TIMEOUT_SECS: u64 = 10;

/// Raw `[<plugin>.tls]` TOML table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub cert: String,
    pub key: String,
    pub client_ca: Option<String>,
    #[serde(default)]
    pub client_auth: ClientAuth,
    #[serde(default)]
    pub min_version: MinVersion,
    pub handshake_timeout_secs: Option<u64>,
}

/// Client certificate verification policy for mTLS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientAuth {
    #[default]
    None,
    Optional,
    Required,
}

impl fmt::Display for ClientAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::None => "none",
            Self::Optional => "optional",
            Self::Required => "required",
        };
        f.write_str(s)
    }
}

/// Minimum TLS protocol version accepted by a listener.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum MinVersion {
    #[default]
    #[serde(rename = "1.2")]
    Tls12,
    #[serde(rename = "1.3")]
    Tls13,
}

/// Validated TLS settings with config-relative paths resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub cert: PathBuf,
    pub key: PathBuf,
    pub client_ca: Option<PathBuf>,
    pub client_auth: ClientAuth,
    pub min_version: MinVersion,
    pub handshake_timeout: Duration,
}

/// Parses and validates `[<plugin>.tls]` without reading PEM files from disk.
pub fn parse(section: Section, dir: &Path, plugin: &str, listen: &ListenAddr) -> Result<Settings> {
    if matches!(listen, ListenAddr::Unix(_)) {
        bail!("{plugin}.tls is not supported on unix listeners");
    }

    if section.cert.trim().is_empty() {
        bail!("{plugin}.tls.cert is required");
    }
    if section.key.trim().is_empty() {
        bail!("{plugin}.tls.key is required");
    }

    let cert = opt_path(dir, Some(&section.cert))?
        .expect("non-empty cert path resolves against config dir");
    let key =
        opt_path(dir, Some(&section.key))?.expect("non-empty key path resolves against config dir");

    let client_ca = match section.client_ca.as_deref() {
        None => None,
        Some(raw) if raw.trim().is_empty() => bail!("{plugin}.tls.client_ca must not be empty"),
        Some(raw) => opt_path(dir, Some(raw))?,
    };

    match (section.client_auth, &client_ca) {
        (ClientAuth::Optional | ClientAuth::Required, None) => {
            bail!(
                "{plugin}.tls.client_ca is required when {plugin}.tls.client_auth is \"{}\"",
                section.client_auth
            );
        }
        (ClientAuth::None, Some(_)) => {
            bail!("{plugin}.tls.client_ca is configured but {plugin}.tls.client_auth is \"none\"");
        }
        _ => {}
    }

    let handshake_timeout = nonzero_timeout(
        &format!("{plugin}.tls"),
        "handshake_timeout_secs",
        section
            .handshake_timeout_secs
            .unwrap_or(DEFAULT_HANDSHAKE_TIMEOUT_SECS),
    )?;

    Ok(Settings {
        cert,
        key,
        client_ca,
        client_auth: section.client_auth,
        min_version: section.min_version,
        handshake_timeout,
    })
}

/// Validates TLS PEM files, key-to-certificate match, and CA bundle before workers start.
pub fn validate_files(settings: &Settings, plugin: &str) -> Result<()> {
    let _ = super::build_server_config(settings, &[])
        .with_context(|| format!("validating {plugin}.tls files"))?;
    Ok(())
}
