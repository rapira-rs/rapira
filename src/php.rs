use std::path::PathBuf;

use anyhow::Context;
use clap::Args;

use crate::logging;
use crate::signals::{CLI_SIGNALS, Signals};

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

    // Keep SIGUSR1 and SIGUSR2 on default OS disposition in CLI mode.
    let signals = Signals::block(&CLI_SIGNALS).context("blocking host signals")?;
    rapira_sapi::block_timer_signal().context("blocking the PHP execution timer signal")?;

    // Start the signal thread before PHP startup so signals are never dropped during MINIT or preload.
    signals
        .start(move |sig| match sig {
            libc::SIGINT | libc::SIGTERM | libc::SIGQUIT | libc::SIGHUP => {
                rapira_sapi::exit::exit(128 + sig);
            }
            _ => {}
        })
        .context("starting the signal thread")?;

    // CLI mode uses native PHP getenv() and putenv(). Do not add background Rust threads that read std::env while rapira-main runs.
    let ini = rapira_sapi::CliIniConfig {
        path: php_ini,
        ignore_ini: no_php_ini,
        entries: ini_entries,
    };
    let engine = rapira_sapi::Engine::start_cli(ini)?;

    let code = engine.run_cli_script(script, &command[1..])?;
    drop(engine);
    Ok(code)
}
