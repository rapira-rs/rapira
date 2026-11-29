use anyhow::{Context, bail, ensure};
use clap::{Args, CommandFactory, Parser, Subcommand};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::PathBuf;

mod logging;
mod pack;
mod pidfile;
mod server;
mod settings;
mod signals;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// The class register functions of the linked plugins. MINIT calls them in this order.
static PLUGIN_REGISTERS: [unsafe extern "C" fn(); 2] = [
    rapira_http::rapira_http_register_classes,
    rapira_grpc::rapira_grpc_register_classes,
];

#[derive(Parser)]
#[command(name = "rapira", version, about)]
struct Cli {
    /// Extract an embedded application bundle into this directory (also via RAPIRA_EXTRACT_DIR).
    #[arg(long, value_name = "DIR")]
    extract_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the server and serve requests.
    Serve(ServeArgs),
    /// Pack a PHP application directory into a standalone executable.
    Pack(pack::PackArgs),
}

#[derive(Args)]
struct ServeArgs {
    /// Path to rapira.toml. Relative paths inside the file resolve against its directory.
    #[arg(value_name = "CONFIG")]
    config: PathBuf,
}

fn default_extract_dir() -> anyhow::Result<PathBuf> {
    // SAFETY: geteuid always succeeds and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let base = std::env::var_os("TMPDIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    let dir = base.join(format!("rapira-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(e).with_context(|| format!("creating extract directory {}", dir.display()));
        }
    }
    let meta = std::fs::symlink_metadata(&dir)
        .with_context(|| format!("inspecting extract directory {}", dir.display()))?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && (meta.mode() & 0o077) == 0,
        "extract directory {} must be a private directory (0700) owned by uid {uid}",
        dir.display()
    );
    Ok(dir)
}

fn main() -> anyhow::Result<()> {
    let signals = signals::Signals::block()?;
    rapira_sapi::block_timer_signal()?;
    // Transparent huge pages increase the resident size of allocator regions. https://man7.org/linux/man-pages/man2/PR_SET_THP_DISABLE.2const.html
    #[cfg(target_os = "linux")]
    // SAFETY: prctl with integer arguments only; the kernel reads all four as unsigned long.
    unsafe {
        libc::prctl(
            libc::PR_SET_THP_DISABLE,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };

    let cli = Cli::parse();
    match cli.command {
        Some(Commands::Serve(args)) => {
            if cli.extract_dir.is_some() {
                bail!(
                    "--extract-dir applies only when running an embedded bundle without a subcommand"
                );
            }
            let settings = settings::resolve(&args.config)?;
            logging::init(&settings.log);
            server::serve(settings, signals, rapira_sapi::PhpIni::Default)
        }
        Some(Commands::Pack(args)) => {
            if cli.extract_dir.is_some() {
                bail!("--extract-dir cannot be combined with `pack`");
            }
            pack::run(args)
        }
        None => {
            if let Some(bundle) = rapira_bundle::load_embedded()? {
                let extract_dir = match cli.extract_dir.or_else(|| {
                    std::env::var_os("RAPIRA_EXTRACT_DIR")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                }) {
                    Some(dir) => dir,
                    None => default_extract_dir()?,
                };
                let extracted = rapira_bundle::extract_to_dir(&bundle, &extract_dir)?;
                let php_ini = match extracted.php_ini {
                    Some(path) => rapira_sapi::PhpIni::File(path),
                    None => rapira_sapi::PhpIni::Isolated,
                };
                let settings = settings::resolve(&extracted.config)?;
                logging::init(&settings.log);
                return server::serve(settings, signals, php_ini);
            }
            if cli.extract_dir.is_some() {
                bail!("--extract-dir requires an embedded application bundle");
            }
            Cli::command().print_help()?;
            println!();
            Ok(())
        }
    }
}
