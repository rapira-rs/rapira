use rapira_config::Mode;
use tests::server_log::{self, AppLog, AppRecord};
use tests::wire::submit;
use tests::{StatusBody, drain, fixture, req};
use tracing::Level;

use crate::harness::Spawn;

/// Runs `script` in classic mode and returns its `app` records and its `php` messages. The fixture must echo `logged` last, so a fixture that stops half way does not look like one that logged nothing.
fn app_records(script: &str) -> AppLog {
    // Every level of the tracing targets app and php reaches the log.
    let mut srv = Spawn::http(Mode::Classic, fixture(script))
        .json_log()
        .rust_log("info,app=trace,php=trace")
        .spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/")).expect("dispatch"));
    // The stop waits for the worker exit, so the log holds every record.
    srv.stop();

    assert_eq!(status, 200, "{script} must run clean (body: {body:?})");
    assert!(body.contains("logged"), "{script} ran to the end: {body:?}");
    server_log::app_records(&srv.log_file())
}

/// Returns the one `app` record that `script` must leave. The count check fails the test on a stray extra record and does not ignore it.
fn app_record(script: &str) -> AppRecord {
    let records = app_records(script).records;
    assert_eq!(
        records.len(),
        1,
        "{script} must log exactly one app record (got {records:?})"
    );
    records.into_iter().next().expect("checked above")
}

/// Every LogLevel case reaches the matching tracing level; an omitted argument gives Info.
#[test]
fn log_levels_map_onto_tracing_levels() {
    #[derive(Debug, PartialEq)]
    struct Logged<'a> {
        level: Level,
        message: &'a str,
    }

    let records = app_records("app_logger/app-logger-levels.php").records;

    let got: Vec<Logged> = records
        .iter()
        .map(|r| Logged {
            level: r.level,
            message: &r.message,
        })
        .collect();

    assert_eq!(
        got,
        vec![
            Logged {
                level: Level::ERROR,
                message: "lvl-error"
            },
            Logged {
                level: Level::WARN,
                message: "lvl-warning"
            },
            Logged {
                level: Level::INFO,
                message: "lvl-info"
            },
            Logged {
                level: Level::DEBUG,
                message: "lvl-debug"
            },
            Logged {
                level: Level::TRACE,
                message: "lvl-trace"
            },
            Logged {
                level: Level::INFO,
                message: "lvl-omitted"
            },
        ],
        "each case must map to its own level, in order"
    );
}

/// Absent and empty contexts carry no field, not an empty JSON object.
#[test]
fn log_context_is_json_encoded() {
    let records = app_records("app_logger/app-logger-context.php").records;
    let find = |needle: &str| {
        records
            .iter()
            .find(|r| r.message == needle)
            .unwrap_or_else(|| panic!("no {needle:?} record in {records:?}"))
    };

    assert_eq!(
        find("ctx-absent").context,
        "",
        "an omitted context adds no field"
    );
    assert_eq!(
        find("ctx-empty").context,
        "",
        "an empty array adds no field"
    );

    let ctx = &find("ctx-full").context;
    for fragment in [
        r#""route":"\/orders""#,
        r#""tries":3"#,
        r#""ok":false"#,
        r#""nested":{"id":42}"#,
    ] {
        assert!(ctx.contains(fragment), "missing {fragment} in {ctx:?}");
    }
}

/// The PSR-3 context `['exception' => $e]` stays diagnosable. The Throwable state is in private properties.
#[test]
fn log_context_carries_a_throwable() {
    let AppRecord {
        level,
        context: ctx,
        ..
    } = app_record("app_logger/app-logger-exception.php");
    assert_eq!(level, Level::ERROR);

    for fragment in [
        "LogicException",
        "outer failure",
        "42",
        "app-logger-exception.php",
    ] {
        assert!(
            ctx.contains(fragment),
            "a logged exception must be diagnosable: no {fragment:?} in {ctx:?}"
        );
    }
    assert!(
        ctx.contains("inner cause"),
        "the previous exception must survive: {ctx:?}"
    );
    assert!(
        ctx.contains(r#""order":"A-1""#),
        "sibling key lost: {ctx:?}"
    );
}

/// A Throwable property that the engine computes into a temporary zval is released after the copy: repeated log calls keep no memory.
#[test]
fn log_context_releases_a_computed_throwable_property() {
    struct Case {
        name: &'static str,
        path: &'static str,
    }
    let cases = [
        Case {
            name: "message from __get after unset",
            path: "/?case=get",
        },
        Case {
            name: "message from a get hook",
            path: "/?case=hook",
        },
    ];

    let srv = Spawn::http(
        Mode::Dispatcher,
        fixture("app_logger/app-logger-computed-throwable-worker.php"),
    )
    .spawn();
    for case in cases {
        let StatusBody { status, body } =
            drain(submit(srv.addr, req(case.path)).expect("dispatch"));
        // The body is the memory_get_usage() growth in bytes.
        assert_eq!((status, body.as_str()), (200, "0"), "{}", case.name);
    }
}

/// A context value json_encode cannot represent must not throw, drop the record, or lose siblings.
#[test]
fn log_context_tolerates_unencodable_values() {
    let AppRecord {
        level,
        message: msg,
        context: ctx,
    } = app_record("app_logger/app-logger-unencodable.php");

    assert_eq!(level, Level::ERROR);
    assert_eq!(msg, "hostile");
    let values: serde_json::Value = serde_json::from_str(&ctx).expect("JSON context");
    assert_eq!(
        values,
        serde_json::json!({
            "keep": "visible", "zero": 0, "json_enum": "encoded", "closure": {},
            "object": {"bad": null, "enum": null, "ok": 0}, "from_json": null,
            "resource": null, "nan": null, "inf": null, "negative_inf": null,
            "nested": {"values": [0, null, null, null, "encoded", {}]},
            "bytes": null, "pure_enum": null,
        })
    );
}

/// Common context values encode as expected and non-public properties never leak.
#[test]
fn log_context_encodes_common_php_values() {
    let AppRecord { context: ctx, .. } = app_record("app_logger/app-logger-values.php");

    for fragment in [
        r#""obj":{"id":"acc_1","note":null}"#,
        r#""money":{"cents":1250}"#,
        r#""suit":"H""#,
        r#""nothing":null"#,
        r#""list":[1,2,3]"#,
        r#""deep":{"a":{"b":{"c":"bottom"}}}"#,
        r#""zero":0"#,
    ] {
        assert!(ctx.contains(fragment), "missing {fragment} in {ctx:?}");
    }
    assert!(
        !ctx.contains("private") && !ctx.contains("protected"),
        "non-public properties must not leak: {ctx:?}"
    );
}

/// createFromDateString() DateIntervals encode as `from_string` and `date_string`, not as y, m and d.
#[test]
fn app_logger_dateinterval_easy() {
    let AppRecord {
        level,
        message: msg,
        context: ctx,
    } = app_record("app_logger/app-logger-dateinterval.php");

    assert_eq!(level, Level::ERROR);
    assert_eq!(msg, "date-interval");
    assert_eq!(
        ctx.as_str(),
        concat!(
            r#"{"fromSpec":{"y":0,"m":1,"d":2,"h":0,"i":0,"s":0,"f":0,"#,
            r#""invert":0,"days":false,"from_string":false},"#,
            r#""fromDateString":{"from_string":true,"date_string":"1 month 2 days"}}"#,
        )
    );
}

/// Reference cycles are cut at the back-edge and raise no PHP diagnostic.
#[test]
fn cycles_are_broken_without_a_diagnostic() {
    let AppLog {
        records,
        php_messages: phpdiag,
    } = app_records("app_logger/limits-cycles.php");
    let [
        AppRecord {
            level,
            context: ctx,
            ..
        },
    ] = records.as_slice()
    else {
        panic!("expected one app record, got {records:?}");
    };

    assert_eq!(*level, Level::ERROR);
    assert!(
        ctx.contains(r#""objects":{"bar":{"foo":null}}"#),
        "object cycle must be cut at the back-edge: {ctx:?}"
    );
    assert!(
        ctx.contains(r#""arrays":{"x":{"foo":"bar","y":null}}"#),
        "reference cycle must be cut at the back-edge: {ctx:?}"
    );
    assert!(
        ctx.contains(r#""keep":"visible""#),
        "siblings of a cycle must survive: {ctx:?}"
    );
    assert!(phpdiag.is_empty(), "cycles must raise nothing: {phpdiag:?}");
}

/// A throwing jsonSerialize() must not escape log(): the record still reaches the log.
#[test]
fn log_survives_a_throwing_json_serializer() {
    let AppRecord {
        level,
        message: msg,
        context: ctx,
    } = app_record("app_logger/app-logger-throwing-serializer.php");
    assert_eq!(level, Level::ERROR);
    assert_eq!(msg, "bombed");
    assert!(ctx.contains(r#""keep":"visible""#), "got: {ctx:?}");
    assert!(ctx.contains(r#""bomb":null"#), "got: {ctx:?}");
}

/// exit() inside a serializer is an unwind-exit, not a serialization failure, so log() must not suppress it.
#[test]
fn log_preserves_exit_from_a_serializer() {
    let srv = Spawn::http(
        Mode::Classic,
        fixture("app_logger/app-logger-exit-in-serializer.php"),
    )
    .spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/")).expect("dispatch"));

    assert_eq!(status, 200);
    assert!(body.contains("quitting"), "got: {body:?}");
    assert!(
        !body.contains("after-log"),
        "exit() must terminate the script, not be cleared (got: {body:?})"
    );
}

/// Throwable diagnostic fields go through value normalization, reference previous is dereferenced, cyclic previous is cut, and clearing outer previous keeps nested previous pinned.
#[test]
fn log_context_normalizes_throwable_fields_and_previous_chains() {
    let AppRecord {
        level,
        message,
        context,
    } = app_record("app_logger/app-logger-throwable-hostile.php");
    assert_eq!(level, Level::ERROR);
    assert_eq!(message, "hostile-throwables");
    let v: serde_json::Value = serde_json::from_str(&context).expect("valid JSON context");
    assert_eq!(v["bad"]["class"], "HostileException");
    assert!(
        v["bad"]["message"].is_null(),
        "NAN message must normalize to null: {v}"
    );
    assert!(
        v["bad"]["code"].is_null(),
        "pure enum code must normalize to null: {v}"
    );
    assert_eq!(v["ref"]["class"], "Exception");
    assert_eq!(v["ref"]["previous"]["class"], "RuntimeException");
    assert_eq!(v["ref"]["previous"]["message"], "ref-inner");
    assert_eq!(v["ref"]["previous"]["code"], 9);
    assert_eq!(v["cycle"]["class"], "Exception");
    assert_eq!(v["cycle"]["message"], "cycle-node");
    assert!(
        v["cycle"].get("previous").is_none(),
        "cyclic previous reference must be cut: {v}"
    );
    assert_eq!(v["detached"]["class"], "Exception");
    assert_eq!(v["detached"]["message"], "detaching-outer");
    assert_eq!(v["detached"]["previous"]["class"], "Exception");
    assert_eq!(v["detached"]["previous"]["message"], "detached-message");
    assert_eq!(
        v["detached"]["previous"]["code"], 42,
        "previous Throwable must stay pinned after outer->previous is cleared: {v}"
    );
}

/// exit() inside a hooked property bails immediately without running later hooks or emitting a log record.
#[test]
fn log_context_bails_immediately_on_exit_in_hook() {
    let mut srv = Spawn::http(
        Mode::Classic,
        fixture("app_logger/app-logger-exit-in-hook.php"),
    )
    .json_log()
    .rust_log("info,app=trace,php=trace")
    .spawn();
    let marker = srv.dir.join("second-hook-ran");
    let path = format!("/?marker={}", marker.display());
    let StatusBody { status, body } = drain(submit(srv.addr, req(&path)).expect("dispatch"));
    srv.stop();

    assert_eq!(status, 200);
    assert!(body.contains("exiting-in-hook"), "got: {body:?}");
    assert!(!body.contains("after-log"), "got: {body:?}");
    assert!(
        !marker.exists(),
        "later property hook must not execute after exit()"
    );
    let records = server_log::app_records(&srv.log_file()).records;
    assert!(
        records.is_empty(),
        "no app log record may be emitted when a hook exits, got {records:?}"
    );
}

/// Failing object property lookup (lazy ghost throwing initializer) emits null, and private/protected hooks never leak or corrupt stdClass properties.
#[test]
fn log_context_emits_null_when_properties_fail_and_skips_private_hooks() {
    let AppRecord {
        level,
        message,
        context,
    } = app_record("app_logger/app-logger-lazy-and-private-hooks.php");
    assert_eq!(level, Level::ERROR);
    assert_eq!(message, "lazy-and-hooks");
    let v: serde_json::Value = serde_json::from_str(&context).expect("valid JSON context");
    assert!(
        v["ghost"].is_null(),
        "throwing lazy ghost must emit null, got {v}"
    );
    assert_eq!(
        v["hooked"],
        serde_json::json!({
            "visible": "public-ok",
            "publicHook": "hooked-public",
        })
    );
    assert_eq!(v["keep"], true);
}
