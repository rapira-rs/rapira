use anyhow::{Context, bail, ensure};
use clap::{Args, CommandFactory, Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

mod logging;
mod pack;
mod php;
mod pidfile;
mod server;
mod settings;
mod signals;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// The lifecycle hooks of the linked server plugins. MINIT, RSHUTDOWN, and request teardown call them in this order in `rapira serve`.
pub(crate) const PLUGIN_HOOKS: &[rapira_sapi::PluginHooks] = &[
    rapira_sapi::PluginHooks::classes(rapira_http::rapira_http_register_classes),
    rapira_sapi::PluginHooks::classes(rapira_grpc::rapira_grpc_register_classes),
    rapira_sapi::PluginHooks {
        register_classes: Some(rapira_kv::rapira_kv_register_classes),
        rshutdown: Some(rapira_kv::rapira_kv_rshutdown),
        forget: Some(rapira_kv::rapira_kv_forget),
    },
    #[cfg(feature = "temporal")]
    rapira_sapi::PluginHooks {
        register_classes: Some(rapira_temporal::rapira_temporal_register_classes),
        rshutdown: Some(rapira_temporal::rapira_temporal_rshutdown),
        forget: Some(rapira_temporal::rapira_temporal_forget),
    },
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
    /// Run a PHP script in CLI mode (`PHP_SAPI === "cli"`).
    Php(php::PhpArgs),
}

#[derive(Args)]
struct ServeArgs {
    /// Path to rapira.toml. Relative paths inside the file resolve against its directory.
    #[arg(value_name = "CONFIG")]
    config: PathBuf,
}

fn main() -> ExitCode {
    let result = run();
    rapira_sapi::exit::cleanup();
    match result {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("Error: {err:?}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> anyhow::Result<u8> {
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
            server::serve(settings, rapira_sapi::PhpIni::Default)?;
            Ok(0)
        }
        Some(Commands::Pack(args)) => {
            if cli.extract_dir.is_some() {
                bail!("--extract-dir cannot be combined with `pack`");
            }
            pack::run(args)?;
            Ok(0)
        }
        Some(Commands::Php(args)) => {
            if cli.extract_dir.is_some() {
                bail!("--extract-dir cannot be combined with `php`");
            }
            php::run(args)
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
                server::serve(settings, php_ini)?;
                return Ok(0);
            }
            if cli.extract_dir.is_some() {
                bail!("--extract-dir requires an embedded application bundle");
            }
            Cli::command().print_help()?;
            println!();
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_php_flags_and_trailing_script_arguments() {
        struct Case {
            name: &'static str,
            argv: &'static [&'static str],
            want_extract_dir: bool,
            want_ini: Option<&'static str>,
            want_no_ini: bool,
            want_d: &'static [&'static str],
            want_script: &'static str,
            want_args: &'static [&'static str],
        }
        let cases = [
            Case {
                name: "basic script without options",
                argv: &["rapira", "php", "worker.php"],
                want_extract_dir: false,
                want_ini: None,
                want_no_ini: false,
                want_d: &[],
                want_script: "worker.php",
                want_args: &[],
            },
            Case {
                name: "php flags before script and script flags after script",
                argv: &[
                    "rapira",
                    "php",
                    "-c",
                    "/etc/php.ini",
                    "-d",
                    "memory_limit=256M",
                    "-d",
                    "display_errors=1",
                    "bin/console",
                    "cache:clear",
                    "--env=prod",
                    "-v",
                ],
                want_extract_dir: false,
                want_ini: Some("/etc/php.ini"),
                want_no_ini: false,
                want_d: &["memory_limit=256M", "display_errors=1"],
                want_script: "bin/console",
                want_args: &["cache:clear", "--env=prod", "-v"],
            },
            Case {
                name: "explicit separator before script keeps script flags verbatim",
                argv: &["rapira", "php", "-n", "--", "script.php", "-c", "user.cfg"],
                want_extract_dir: false,
                want_ini: None,
                want_no_ini: true,
                want_d: &[],
                want_script: "script.php",
                want_args: &["-c", "user.cfg"],
            },
            Case {
                name: "separator after script passes through like stock php cli",
                argv: &["rapira", "php", "-n", "script.php", "--", "-c", "user.cfg"],
                want_extract_dir: false,
                want_ini: None,
                want_no_ini: true,
                want_d: &[],
                want_script: "script.php",
                want_args: &["--", "-c", "user.cfg"],
            },
            Case {
                name: "script flags without separator pass verbatim to php",
                argv: &["rapira", "php", "bin/console", "-c", "dev", "--help"],
                want_extract_dir: false,
                want_ini: None,
                want_no_ini: false,
                want_d: &[],
                want_script: "bin/console",
                want_args: &["-c", "dev", "--help"],
            },
            Case {
                name: "extract-dir parses alongside php so run() rejects it",
                argv: &["rapira", "--extract-dir", "/tmp/out", "php", "worker.php"],
                want_extract_dir: true,
                want_ini: None,
                want_no_ini: false,
                want_d: &[],
                want_script: "worker.php",
                want_args: &[],
            },
        ];

        for case in cases {
            let cli = Cli::try_parse_from(case.argv).expect(case.name);
            assert_eq!(
                cli.extract_dir.is_some(),
                case.want_extract_dir,
                "case: {}",
                case.name
            );
            let Some(Commands::Php(args)) = cli.command else {
                panic!("expected Commands::Php for case: {}", case.name);
            };
            assert_eq!(
                args.php_ini.as_deref(),
                case.want_ini.map(Path::new),
                "case: {}",
                case.name
            );
            assert_eq!(args.no_php_ini, case.want_no_ini, "case: {}", case.name);
            assert_eq!(args.ini_entries, case.want_d, "case: {}", case.name);
            assert_eq!(
                Path::new(&args.command[0]),
                Path::new(case.want_script),
                "case: {}",
                case.name
            );
            assert_eq!(&args.command[1..], case.want_args, "case: {}", case.name);
        }
    }
}
