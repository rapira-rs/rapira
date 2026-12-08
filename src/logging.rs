use rapira_config::{LogFormat, LogLevel, LogSettings};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

pub fn init_cli() {
    init(&LogSettings {
        level: LogLevel::Warn,
        format: LogFormat::Plain,
        targets: BTreeMap::new(),
    });
}

pub fn init(log: &LogSettings) {
    let filter = build_filter(std::env::var("RUST_LOG").ok().as_deref(), log);
    let tty: bool = io::stderr().is_terminal();
    tracing_subscriber::registry()
        .with(filter)
        .with(make_layer(log.format, tty))
        .init();
}

fn build_filter(rust_log: Option<&str>, log: &LogSettings) -> EnvFilter {
    match rust_log {
        Some(s) if !s.trim().is_empty() => EnvFilter::new(s),
        _ => {
            let mut spec = log.level.as_str().to_owned();
            for (target, level) in &log.targets {
                let _ = write!(spec, ",{target}={}", level.as_str());
            }
            EnvFilter::builder()
                .parse(&spec)
                .expect("resolve_log validated every target")
        }
    }
}

fn make_layer<S>(format: LogFormat, tty: bool) -> Box<dyn Layer<S> + Send + Sync>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    match format {
        LogFormat::Json => tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(false)
            .with_span_list(false)
            .with_writer(io::stderr)
            .boxed(),
        LogFormat::Plain => {
            // The default ANSI setting reads NO_COLOR, and with_ansi overrides it. https://docs.rs/tracing-subscriber/0.3.18/tracing_subscriber/fmt/struct.Layer.html#method.with_ansi
            let layer = tracing_subscriber::fmt::layer().with_writer(io::stderr);
            if tty {
                layer.boxed()
            } else {
                layer.with_ansi(false).boxed()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rapira_config::LogLevel;
    use std::collections::BTreeMap;

    fn settings(level: LogLevel, targets: &[(&str, LogLevel)]) -> LogSettings {
        LogSettings {
            level,
            format: LogFormat::Plain,
            targets: targets
                .iter()
                .map(|(t, l)| (t.to_string(), *l))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    #[test]
    fn config_levels_are_valid_filter_directives() {
        struct Case {
            name: &'static str,
            rust_log: Option<&'static str>,
            level: LogLevel,
            targets: &'static [(&'static str, LogLevel)],
            want: &'static str,
        }
        let cases = [
            Case {
                name: "error level",
                rust_log: None,
                level: LogLevel::Error,
                targets: &[],
                want: "error",
            },
            Case {
                name: "warn level",
                rust_log: None,
                level: LogLevel::Warn,
                targets: &[],
                want: "warn",
            },
            Case {
                name: "info level",
                rust_log: None,
                level: LogLevel::Info,
                targets: &[],
                want: "info",
            },
            Case {
                name: "debug level",
                rust_log: None,
                level: LogLevel::Debug,
                targets: &[],
                want: "debug",
            },
            Case {
                name: "trace level",
                rust_log: None,
                level: LogLevel::Trace,
                targets: &[],
                want: "trace",
            },
            Case {
                name: "per-target level overrides",
                rust_log: None,
                level: LogLevel::Info,
                targets: &[("http", LogLevel::Debug), ("php", LogLevel::Warn)],
                want: "http=debug,php=warn,info",
            },
            Case {
                name: "RUST_LOG overrides config level and targets",
                rust_log: Some("warn"),
                level: LogLevel::Debug,
                targets: &[("http", LogLevel::Trace)],
                want: "warn",
            },
            Case {
                name: "blank RUST_LOG falls back to config",
                rust_log: Some("   "),
                level: LogLevel::Error,
                targets: &[],
                want: "error",
            },
        ];
        for case in cases {
            let filter = build_filter(case.rust_log, &settings(case.level, case.targets));
            assert_eq!(filter.to_string(), case.want, "{}", case.name);
        }
    }
}
