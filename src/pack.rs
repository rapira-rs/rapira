use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use clap::Args;
use rapira_bundle::archive::validate_relative_path;
use rapira_bundle::{
    PackOptions, binary_has_embedded_bundle, embed_into_binary, has_embedded_bundle, pack_dir,
};

use crate::settings::FileConfig;

#[derive(Args)]
pub(crate) struct PackArgs {
    /// Directory containing the PHP application and rapira.toml.
    #[arg(value_name = "APP_DIR")]
    pub(crate) app_dir: PathBuf,
    /// Path of the output standalone executable.
    #[arg(short, long, value_name = "PATH")]
    pub(crate) output: PathBuf,
    /// Base rapira binary to embed into. Defaults to the running rapira executable.
    #[arg(long, value_name = "BINARY")]
    pub(crate) base: Option<PathBuf>,
    /// Path to rapira.toml relative to APP_DIR.
    #[arg(long, default_value = "rapira.toml", value_name = "REL")]
    pub(crate) config: String,
    /// Optional php.ini path relative to APP_DIR.
    #[arg(long, value_name = "REL")]
    pub(crate) php_ini: Option<String>,
    /// Zstd compression level (1..=22).
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(i32).range(1..=22))]
    pub(crate) level: i32,
}

pub(crate) fn run(args: PackArgs) -> anyhow::Result<()> {
    let app_dir = fs::canonicalize(&args.app_dir)
        .with_context(|| format!("resolving application directory {}", args.app_dir.display()))?;
    ensure!(
        app_dir.is_dir(),
        "application path {} is not a directory",
        app_dir.display()
    );

    let config_rel = validate_relative_path(&args.config)
        .with_context(|| format!("invalid --config path {:?}", args.config))?;
    validate_config(&app_dir.join(&config_rel))?;

    let php_ini_rel = match &args.php_ini {
        Some(rel) => {
            let valid = validate_relative_path(rel)
                .with_context(|| format!("invalid --php-ini path {rel:?}"))?;
            let full = app_dir.join(&valid);
            ensure!(
                full.is_file(),
                "php.ini file {} does not exist or is not a regular file",
                full.display()
            );
            Some(valid)
        }
        None => None,
    };

    let base_path = match args.base {
        Some(path) => path,
        None => {
            if has_embedded_bundle()? {
                bail!(
                    "the running binary already contains an embedded bundle; pass --base <BINARY> with a clean rapira executable"
                );
            }
            std::env::current_exe().context("locating current rapira executable")?
        }
    };
    let base_bytes = fs::read(&base_path)
        .with_context(|| format!("reading base binary {}", base_path.display()))?;
    ensure!(
        !binary_has_embedded_bundle(&base_bytes),
        "base binary {} already contains an embedded bundle; pass a clean rapira executable",
        base_path.display()
    );

    let abs_output = std::path::absolute(&args.output)
        .with_context(|| format!("resolving output path {}", args.output.display()))?;
    let opts = PackOptions {
        config: config_rel,
        php_ini: php_ini_rel,
        compression_level: args.level,
        skip_output: Some(abs_output.clone()),
    };
    let bundle_bytes = pack_dir(&app_dir, &opts)?;
    embed_into_binary(&base_bytes, &bundle_bytes, &abs_output)?;
    println!(
        "packed {} into {} ({} bytes bundle)",
        app_dir.display(),
        abs_output.display(),
        bundle_bytes.len()
    );
    Ok(())
}

fn validate_config(config_path: &Path) -> anyhow::Result<()> {
    let text = fs::read_to_string(config_path)
        .with_context(|| format!("reading config file {}", config_path.display()))?;
    let file: FileConfig = toml::from_str(&text)
        .with_context(|| format!("parsing config file {}", config_path.display()))?;
    ensure!(
        file.has_plugin(),
        "no plugin configured in {}: add an [http] or a [grpc] table",
        config_path.display()
    );
    Ok(())
}
