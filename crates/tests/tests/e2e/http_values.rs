use rapira_config::Mode;
use tests::wire::submit;
use tests::{StatusBody, drain, fixture, req};

use crate::harness::Spawn;

/// Checks that the Http value objects construct, and that they refuse a readonly reassignment, a wrong arity and a bad address union.
#[test]
fn value_objects_construct_and_refuse() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("http_values/construct.php")).spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);

    assert_eq!(status, 200, "construction must succeed (body: {body:?})");
    let lines: Vec<&str> = body.lines().collect();
    for line in [
        "tls-class: Rapira\\Tls",
        "tls-null-cipher: NULL h3",
        "POST /upload?x=1 HTTP/2",
        "203.0.113.7:44123",
        "server-path=NULL",
        "note=hello",
        "me.png 512",
        "media-type=NULL",
        "unix-path=/run/x.sock",
        "h2 NULL",
        "example.test:8443 1722700000.25",
        "tls-null: NULL",
        "readonly: enforced",
        "arity: enforced",
        r"union: Rapira\Http\Request::__construct(): Argument #8 ($remote) must be of type Rapira\InetAddress|Rapira\UnixAddress, string given",
        "double-construct: enforced",
        "tls-null-cipher-readonly: enforced",
        "done",
    ] {
        assert!(lines.contains(&line), "missing {line:?} in {body:?}");
    }
    Ok(())
}
