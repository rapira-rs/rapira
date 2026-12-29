//! The `[grpc.auth]` table and its settings.

use std::path::{Path, PathBuf};

use anyhow::bail;
use rapira_config::opt_path;
use serde::Deserialize;

/// The `[grpc.auth]` table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Section {
    pub(crate) tokens_file: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Settings {
    /// One bearer token per line.
    pub(crate) tokens_file: PathBuf,
}

pub(crate) fn resolve(section: Section, dir: &Path) -> anyhow::Result<Settings> {
    let Some(tokens_file) = opt_path(dir, section.tokens_file.as_deref())? else {
        bail!("grpc.auth.tokens_file is required");
    };
    Ok(Settings { tokens_file })
}
