use clap::{Args, CommandFactory, Parser, Subcommand};
use std::path::PathBuf;

mod logging;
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
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the server and serve requests.
    Serve(ServeArgs),
}

#[derive(Args)]
struct ServeArgs {
    /// Path to rapira.toml. Relative paths inside the file resolve against its directory.
    #[arg(value_name = "CONFIG")]
    config: PathBuf,
}

// Standard system CA bundle locations probed when static OpenSSL has no SSL_CERT_FILE or SSL_CERT_DIR.
#[cfg(any(php_static, test))]
const CA_BUNDLE_CANDIDATES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

#[cfg(any(php_static, test))]
fn select_ca_bundle<F>(
    ssl_cert_file: Option<&std::ffi::OsStr>,
    ssl_cert_dir: Option<&std::ffi::OsStr>,
    mut exists: F,
) -> Option<&'static str>
where
    F: FnMut(&str) -> bool,
{
    if ssl_cert_file.is_some() || ssl_cert_dir.is_some() {
        return None;
    }
    CA_BUNDLE_CANDIDATES.iter().copied().find(|p| exists(p))
}

fn main() -> anyhow::Result<()> {
    #[cfg(php_static)]
    if let Some(bundle) = select_ca_bundle(
        std::env::var_os("SSL_CERT_FILE").as_deref(),
        std::env::var_os("SSL_CERT_DIR").as_deref(),
        |path| std::path::Path::new(path).is_file(),
    ) {
        // SAFETY: main() runs on one thread before server::serve spawns worker or Tokio threads.
        unsafe {
            std::env::set_var("SSL_CERT_FILE", bundle);
        }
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

    match Cli::parse().command {
        Some(Commands::Serve(args)) => {
            let settings = settings::resolve(&args.config)?;
            logging::init(&settings.log);
            server::serve(settings, signals)
        }
        None => {
            Cli::command().print_help()?;
            println!();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::select_ca_bundle;

    #[test]
    fn select_ca_bundle_cases() {
        struct Case {
            name: &'static str,
            ssl_cert_file: Option<&'static str>,
            ssl_cert_dir: Option<&'static str>,
            present: &'static [&'static str],
            want: Option<&'static str>,
        }

        let cases = [
            Case {
                name: "explicit SSL_CERT_FILE skips probing",
                ssl_cert_file: Some("/custom/ca.pem"),
                ssl_cert_dir: None,
                present: &["/etc/ssl/certs/ca-certificates.crt"],
                want: None,
            },
            Case {
                name: "empty SSL_CERT_FILE skips probing",
                ssl_cert_file: Some(""),
                ssl_cert_dir: None,
                present: &["/etc/ssl/certs/ca-certificates.crt"],
                want: None,
            },
            Case {
                name: "explicit SSL_CERT_DIR skips probing",
                ssl_cert_file: None,
                ssl_cert_dir: Some("/custom/certs"),
                present: &["/etc/ssl/certs/ca-certificates.crt"],
                want: None,
            },
            Case {
                name: "debian ubuntu alpine distroless bundle selected",
                ssl_cert_file: None,
                ssl_cert_dir: None,
                present: &["/etc/ssl/certs/ca-certificates.crt"],
                want: Some("/etc/ssl/certs/ca-certificates.crt"),
            },
            Case {
                name: "rhel rocky fedora bundle selected",
                ssl_cert_file: None,
                ssl_cert_dir: None,
                present: &["/etc/pki/tls/certs/ca-bundle.crt"],
                want: Some("/etc/pki/tls/certs/ca-bundle.crt"),
            },
            Case {
                name: "opensuse bundle selected",
                ssl_cert_file: None,
                ssl_cert_dir: None,
                present: &["/etc/ssl/ca-bundle.pem"],
                want: Some("/etc/ssl/ca-bundle.pem"),
            },
            Case {
                name: "macos generic cert.pem selected",
                ssl_cert_file: None,
                ssl_cert_dir: None,
                present: &["/etc/ssl/cert.pem"],
                want: Some("/etc/ssl/cert.pem"),
            },
            Case {
                name: "first candidate wins when multiple bundles exist",
                ssl_cert_file: None,
                ssl_cert_dir: None,
                present: &["/etc/ssl/cert.pem", "/etc/pki/tls/certs/ca-bundle.crt"],
                want: Some("/etc/pki/tls/certs/ca-bundle.crt"),
            },
            Case {
                name: "returns none when no candidate file exists",
                ssl_cert_file: None,
                ssl_cert_dir: None,
                present: &[],
                want: None,
            },
        ];

        for case in cases {
            let got = select_ca_bundle(
                case.ssl_cert_file.map(OsStr::new),
                case.ssl_cert_dir.map(OsStr::new),
                |path| case.present.contains(&path),
            );
            assert_eq!(got, case.want, "{}", case.name);
        }
    }
}
