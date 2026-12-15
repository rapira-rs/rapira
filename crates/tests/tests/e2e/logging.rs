use crate::harness::*;
use rapira_config::Mode;
use rapira_net::ListenAddr;
use std::time::Duration;
use tests::poll;
use tests::server_log;
use tracing::Level;

/// `[log] format = "json"` sets the format of every record, and `RUST_LOG` still sets the filter.
#[test]
fn json_format_shapes_the_log() {
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("shared/echo-worker.php"))
        .json_log()
        .spawn();
    let code = http_get(srv.addr, "/", Duration::from_secs(10))
        .expect("GET /")
        .status;
    assert_eq!(code, 200, "\n{}", diagnostics(&srv));

    poll(Duration::from_secs(2), || {
        let text = std::fs::read_to_string(srv.dir.join("server.log")).unwrap_or_default();
        let banner = text.lines().any(|l| {
            serde_json::from_str::<serde_json::Value>(l).is_ok_and(|v| {
                v["target"] == "rapira"
                    && v["fields"]["message"]
                        .as_str()
                        .is_some_and(|m| m.starts_with("rapira_core v"))
            })
        });

        let complete = &text[..text.rfind('\n').map_or(0, |i| i + 1)];
        for l in complete.lines().filter(|l| !l.is_empty()) {
            assert!(
                serde_json::from_str::<serde_json::Value>(l).is_ok(),
                "non-JSON line in json mode: {l}\n{}",
                diagnostics(&srv)
            );
        }
        banner.then_some(())
    })
    .unwrap_or_else(|| panic!("no JSON banner line in server.log\n{}", diagnostics(&srv)));
}

/// The default `[log]` emits no ANSI escapes on a redirected stderr that is not a tty.
#[test]
fn plain_format_is_uncolored_when_redirected() {
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("shared/echo-worker.php")).spawn();
    let code = http_get(srv.addr, "/", Duration::from_secs(10))
        .expect("GET /")
        .status;
    assert_eq!(code, 200, "\n{}", diagnostics(&srv));

    poll(Duration::from_secs(2), || {
        let text = std::fs::read_to_string(srv.dir.join("server.log")).unwrap_or_default();
        assert!(
            !text.contains('\u{1b}'),
            "ANSI escape in a redirected log:\n{text}"
        );
        text.lines()
            .any(|l| l.contains("INFO") && l.contains("rapira_core v"))
            .then_some(())
    })
    .unwrap_or_else(|| panic!("no plain banner line in server.log\n{}", diagnostics(&srv)));
}

/// `[log.targets] php = "warn"` shows the PHP diagnostics that `level = "error"` alone hides.
#[test]
fn log_targets_php_restores_php_diagnostics() {
    // The filter hides the TCP port in the listener log.
    let dir = scratch_dir();
    let sock = dir.join("http.sock");
    let mut srv = Spawn::http(Mode::Dispatcher, fixture_path("logging/warn-worker.php"))
        .http_listen(ListenAddr::Unix(sock.clone()))
        .toml("[log]\nlevel = \"error\"")
        .no_rust_log()
        .spawn();
    let code = unix_get(&sock, "/").expect("GET /").status;
    assert_eq!(code, 200, "\n{}", diagnostics(&srv));
    srv.stop();
    let text = std::fs::read_to_string(srv.dir.join("server.log")).unwrap_or_default();
    assert!(
        !text.contains("WARN-MARK"),
        "php warning leaked past level = \"error\":\n{text}"
    );

    let srv = Spawn::http(Mode::Dispatcher, fixture_path("logging/warn-worker.php"))
        .http_listen(ListenAddr::Unix(sock.clone()))
        .toml("[log]\nlevel = \"error\"\n[log.targets]\nphp = \"warn\"")
        .no_rust_log()
        .spawn();
    let code = unix_get(&sock, "/").expect("GET /").status;
    assert_eq!(code, 200, "\n{}", diagnostics(&srv));
    assert!(
        wait_log_contains(&srv, "WARN-MARK", Duration::from_secs(2)),
        "php = \"warn\" did not surface the diagnostic\n{}",
        diagnostics(&srv)
    );
}

/// `RUST_LOG` replaces the whole configured filter, so `RUST_LOG=info` takes precedence over `level = "error"`.
#[test]
fn rust_log_replaces_the_config_filter() {
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("logging/warn-worker.php"))
        .toml("[log]\nlevel = \"error\"")
        .spawn();
    let code = http_get(srv.addr, "/", Duration::from_secs(10))
        .expect("GET /")
        .status;
    assert_eq!(code, 200, "\n{}", diagnostics(&srv));

    assert!(
        wait_log_contains(&srv, "WARN-MARK", Duration::from_secs(2)),
        "RUST_LOG=info did not override level = \"error\"\n{}",
        diagnostics(&srv)
    );
}

const MARKS: &str = "logging_mv/marks-worker.php";
const BANNER: &str = "rapira_core v";

/// A RUST_LOG with a directive replaces the `[log]` filter spec. A missing or blank one keeps the spec, and a `[log.targets]` key matches as a target prefix.
#[test]
fn log_filter_source_and_target_prefix() {
    struct Case {
        name: &'static str,
        /// None removes RUST_LOG from the environment.
        rust_log: Option<&'static str>,
        log: &'static str,
        shown: &'static [&'static str],
        hidden: &'static [&'static str],
    }
    let cases = [
        Case {
            name: "config spec with a target prefix",
            rust_log: None,
            log: "[log]\nlevel = \"error\"\n[log.targets]\nph = \"warn\"\n",
            shown: &["WARN-MARK"],
            hidden: &["NOTICE-MARK", BANNER],
        },
        Case {
            name: "RUST_LOG replaces the whole config spec",
            rust_log: Some("info"),
            log: "[log]\nlevel = \"error\"\n[log.targets]\nphp = \"warn\"\n",
            shown: &["WARN-MARK", "NOTICE-MARK", BANNER],
            hidden: &[],
        },
        Case {
            name: "blank RUST_LOG falls back to the config spec",
            rust_log: Some("  "),
            log: "[log]\nlevel = \"error\"\n[log.targets]\nphp = \"warn\"\n",
            shown: &["WARN-MARK"],
            hidden: &["NOTICE-MARK", BANNER],
        },
        Case {
            name: "invalid RUST_LOG directive is dropped, the rest stays",
            rust_log: Some("!!!,warn"),
            log: "[log]\nlevel = \"trace\"\n",
            shown: &["WARN-MARK"],
            hidden: &["NOTICE-MARK", BANNER],
        },
    ];
    for case in cases {
        let dir = scratch_dir();
        let sock = dir.join("http.sock");
        let spawn = Spawn::http(Mode::Dispatcher, fixture_path(MARKS))
            .http_listen(ListenAddr::Unix(sock.clone()))
            .toml(case.log);
        let mut srv = match case.rust_log {
            None => spawn.no_rust_log(),
            Some(filter) => spawn.rust_log(filter),
        }
        .spawn();
        let code = unix_get(&sock, "/").expect("GET /").status;
        assert_eq!(code, 200, "{}\n{}", case.name, diagnostics(&srv));
        srv.stop();
        let text = std::fs::read_to_string(srv.log_file()).expect("read server.log");
        for mark in case.shown {
            assert!(
                text.contains(mark),
                "{}: {mark} missing:\n{text}",
                case.name
            );
        }
        for mark in case.hidden {
            assert!(
                !text.contains(mark),
                "{}: {mark} leaked:\n{text}",
                case.name
            );
        }
    }
}

/// A JSON record nests the event fields under `fields`, names the target and the level, stamps UTC microseconds and carries no span keys.
#[test]
fn json_record_shape() {
    let mut srv = Spawn::http(Mode::Dispatcher, fixture_path(MARKS))
        .json_log()
        .spawn();
    let code = http_get(srv.addr, "/", Duration::from_secs(10))
        .expect("GET /")
        .status;
    assert_eq!(code, 200, "\n{}", diagnostics(&srv));
    srv.stop();
    let text = std::fs::read_to_string(srv.log_file()).expect("read server.log");
    let records: Vec<serde_json::Value> = text
        .lines()
        .filter(|l| l.contains("APP-MARK"))
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect();
    assert_eq!(records.len(), 1, "one JSON record per event:\n{text}");
    let v = &records[0];
    assert_eq!(v["fields"]["message"], "APP-MARK", "{v}");
    assert_eq!(v["fields"]["context"], r#"{"answer":42}"#, "{v}");
    assert_eq!(v["target"], "app", "{v}");
    assert_eq!(v["level"], "INFO", "{v}");
    // The SystemTime timer writes RFC 3339 UTC with microsecond precision.
    let ts = v["timestamp"].as_str().expect("timestamp");
    assert_eq!(ts.len(), "2026-01-01T00:00:00.000000Z".len(), "{ts}");
    assert_eq!(&ts[19..20], ".", "{ts}");
    assert!(ts.ends_with('Z'), "{ts}");
    assert!(v.get("span").is_none() && v.get("spans").is_none(), "{v}");
}

/// A filtered app record does not call a context serializer.
#[test]
fn filtered_log_context_does_not_call_the_serializer() {
    struct Case {
        name: &'static str,
        targets: &'static str,
        body: &'static str,
        records: &'static [(Level, &'static str, &'static str)],
    }
    let cases = [
        Case {
            name: "global level filters the context",
            targets: "",
            body: "skipped",
            records: &[],
        },
        Case {
            name: "another target enables debug",
            targets: "http = \"debug\"",
            body: "skipped",
            records: &[],
        },
        Case {
            name: "app target enables info",
            targets: "app = \"info\"",
            body: "serialized",
            records: &[(Level::INFO, "context-filter", r#"{"item":"value"}"#)],
        },
    ];
    for case in cases {
        let dir = scratch_dir();
        let sock = dir.join("http.sock");
        let mut srv = Spawn::http(Mode::Dispatcher, fixture_path("logging/context-worker.php"))
            .http_listen(ListenAddr::Unix(sock.clone()))
            .toml(&format!(
                "[log]\nlevel = \"warn\"\nformat = \"json\"\n[log.targets]\n{}",
                case.targets
            ))
            .no_rust_log()
            .spawn();
        let response = unix_get(&sock, "/").expect("GET /");
        srv.stop();
        assert_eq!(response.status, 200, "{}\n{}", case.name, diagnostics(&srv));
        assert_eq!(response.body, case.body.as_bytes(), "{}", case.name);
        let records = server_log::app_records(&srv.log_file()).records;
        let got: Vec<(Level, &str, &str)> = records
            .iter()
            .map(|record| {
                (
                    record.level,
                    record.message.as_str(),
                    record.context.as_str(),
                )
            })
            .collect();
        assert_eq!(got, case.records, "{}", case.name);
    }
}
