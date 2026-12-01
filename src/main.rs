use anyhow::{Context, bail, ensure};
use clap::{Args, CommandFactory, Parser, Subcommand};
use std::path::{Path, PathBuf};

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
    /// Extract an embedded application bundle into this directory and run from disk (also via RAPIRA_EXTRACT_DIR).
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

fn main() -> anyhow::Result<()> {
    // Static OpenSSL uses an isolated openssldir, so probe standard host CA bundles when unset.
    #[cfg(php_static)]
    if std::env::var_os("SSL_CERT_FILE").is_none()
        && std::env::var_os("SSL_CERT_DIR").is_none()
        && let Some(bundle) = [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/ca-bundle.pem",
            "/etc/ssl/cert.pem",
        ]
        .into_iter()
        .find(|p| Path::new(p).is_file())
    {
        // SAFETY: main() runs on one thread before server::serve spawns worker or Tokio threads.
        unsafe { std::env::set_var("SSL_CERT_FILE", bundle) };
    }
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
            if let Some(raw) = rapira_bundle::find_embedded()? {
                let extract_dir = cli.extract_dir.or_else(|| {
                    std::env::var_os("RAPIRA_EXTRACT_DIR")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                });
                let (config_path, php_ini) = if let Some(extract_dir) = extract_dir {
                    let extracted = rapira_bundle::extract_to_dir(&raw, &extract_dir)?;
                    drop(raw);
                    let php_ini = match extracted.php_ini {
                        Some(path) => rapira_sapi::PhpIni::File(path),
                        None => rapira_sapi::PhpIni::Isolated,
                    };
                    (extracted.config, php_ini)
                } else {
                    ensure!(
                        rapira_sapi::PHP_VERSION_ID >= 80500,
                        "in-memory VFS requires PHP 8.5 or later; use --extract-dir or RAPIRA_EXTRACT_DIR"
                    );
                    let bundle = rapira_bundle::decode(&raw)?;
                    drop(raw);
                    let vfs = rapira_bundle::init_vfs(bundle);
                    let config_path = PathBuf::from(vfs.config_path());
                    let php_ini = match vfs.php_ini_path() {
                        Some(path) => {
                            let text = rapira_bundle::read_to_string(Path::new(path))
                                .with_context(|| format!("reading embedded {path}"))?;
                            rapira_sapi::PhpIni::Inline(text)
                        }
                        None => rapira_sapi::PhpIni::Isolated,
                    };
                    (config_path, php_ini)
                };
                let settings = settings::resolve(&config_path)?;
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
