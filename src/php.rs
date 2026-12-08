use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use clap::Args;
use tokio::sync::watch;

use crate::logging;
use crate::signals::Signals;

#[derive(Args)]
pub struct PhpArgs {
    /// Path to php.ini file or directory.
    #[arg(short = 'c', value_name = "PATH")]
    pub php_ini: Option<PathBuf>,
    /// Ignore php.ini and additional .ini scan directories.
    #[arg(short = 'n')]
    pub no_php_ini: bool,
    /// Define INI entry (`key=val` or `flag`).
    #[arg(short = 'd', value_name = "KEY[=VAL]")]
    pub ini_entries: Vec<String>,
    /// Script path followed by optional arguments passed to `$argv`.
    #[arg(
        value_name = "SCRIPT [ARGS]...",
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    pub command: Vec<String>,
}

pub fn run(args: PhpArgs) -> anyhow::Result<u8> {
    logging::init_cli();

    let PhpArgs {
        php_ini,
        no_php_ini,
        ini_entries,
        command,
    } = args;
    let script = std::path::Path::new(&command[0]);
    if !std::fs::metadata(script).is_ok_and(|meta| !meta.is_dir()) {
        eprintln!("Could not open input file: {}", script.display());
        return Ok(1);
    }

    let signals = Signals::block().context("blocking host signals")?;
    rapira_sapi::block_timer_signal().context("blocking the PHP execution timer signal")?;

    let ini = rapira_sapi::CliIniConfig {
        path: php_ini,
        ignore_ini: no_php_ini,
        entries: ini_entries,
    };
    let engine = rapira_sapi::Engine::start_cli(&crate::PLUGIN_REGISTERS, 64, ini)?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("rapira-io")
        .build()
        .context("starting the IO runtime")?;

    let (stop, _) = watch::channel(false);
    let graceful = Arc::new(AtomicBool::new(false));
    engine.init_runtime_context(rt.handle().clone(), stop.subscribe(), Arc::clone(&graceful));

    let sig_stop = stop;
    let sig_graceful = graceful;
    let sig_draining = AtomicBool::new(false);
    signals
        .start(move |sig| match sig {
            libc::SIGINT | libc::SIGTERM => {
                if !sig_graceful.load(Ordering::Acquire) {
                    rapira_sapi::exit::exit(128 + sig);
                }
                if !sig_draining.swap(true, Ordering::AcqRel) {
                    sig_stop.send_replace(true);
                } else {
                    rapira_sapi::exit::exit(130);
                }
            }
            libc::SIGQUIT | libc::SIGHUP => {
                rapira_sapi::exit::exit(128 + sig);
            }
            _ => {}
        })
        .context("starting the signal thread")?;

    let code = engine.run_cli_script(script, &command[1..], rt.handle())?;
    drop(engine);
    rt.shutdown_background();
    Ok(code)
}
