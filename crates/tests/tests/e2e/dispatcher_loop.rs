use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use http::header::{CONTENT_TYPE, HOST};
use http::{HeaderValue, Method, Version};
use rapira_config::Mode;
use rapira_net::ListenAddr;
use tests::wire::{Frame, submit};
use tests::{StatusBody, drain, drain_resp, fixture, poll, req, server_log};

use crate::harness::{
    BOOT, EXIT_OK, Exited, Server, Spawn, fixture_path, parse_status_and_body, patterned,
    pool_line, rapira_bin, scratch_dir, signal, slot_line, spooled_files, wait_log_contains,
};

/// The read timeout of a raw socket exchange.
const READ: Duration = Duration::from_secs(10);

/// Writes `request` on `stream` and reads the response to EOF.
/// The request must end the connection (HTTP/1.0, or `connection: close`), and the response must be length-framed.
fn raw_exchange(
    mut stream: impl Read + Write,
    request: &[u8],
) -> anyhow::Result<StatusBody<String>> {
    stream.write_all(request)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let StatusBody { status, body } = parse_status_and_body(&raw)?;
    Ok(StatusBody {
        status,
        body: String::from_utf8_lossy(body).into_owned(),
    })
}

/// Two sequential units go through the echo loop. Then the stop must reach the waiting `receive()` as `ClosedException`.
#[test]
fn exchange_serves_sequential_requests() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/echo-loop-worker.php"))
        .json_log()
        .spawn();

    let resp = drain_resp(submit(srv.addr, req("/first"))?);
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.header("x-rapira-target").as_deref(), Some("/first"));
    assert_eq!(
        resp.body_string(),
        "method=GET body=",
        "empty request body echoes empty"
    );

    let mut rq2 = req("/second");
    *rq2.body_mut() = b"two".to_vec();
    let resp = drain_resp(submit(srv.addr, rq2)?);
    assert_eq!(resp.header("x-rapira-target").as_deref(), Some("/second"));
    assert_eq!(resp.body_string(), "method=GET body=two");

    srv.stop();

    assert_eq!(
        server_log::app_contexts(&srv.log_file(), "drained").len(),
        1,
        "ClosedException must reach the fixture exactly once"
    );
    Ok(())
}

/// `tryReceive()`, `receive(0)` and `receive(50ms)` on an empty but open channel must report null or a timeout, never Closed.
#[test]
fn recv_probes_on_an_empty_channel() -> anyhow::Result<()> {
    let mut srv = Spawn::http(
        Mode::Dispatcher,
        fixture("dispatcher/recv-probes-worker.php"),
    )
    .json_log()
    .spawn();

    server_log::wait_app_record(&srv.log_file(), "recv-probes");
    srv.stop();

    let contexts = server_log::app_contexts(&srv.log_file(), "recv-probes");
    assert_eq!(contexts.len(), 1, "one probe record (got {contexts:?})");
    for fragment in [
        r#""try":"null""#,
        r#""zero":"timeout""#,
        r#""short":"timeout""#,
    ] {
        assert!(
            contexts[0].contains(fragment),
            "missing {fragment} in {:?}",
            contexts[0]
        );
    }
    Ok(())
}

#[test]
fn blocking_receive_preserves_last_activity_until_php_resumes() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/held-worker.php"))
        .json_log()
        .spawn();
    let stamp = |fragment| {
        let row = slot_line(&srv, fragment);
        row.split_once("last_activity_ms=")
            .unwrap()
            .1
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let release = srv.dir.join("release");
    let held = submit(srv.addr, req(&format!("/?release={}", release.display())))?;
    server_log::wait_app_record(&srv.log_file(), "held");
    let active = stamp("state=active handled=0 ");
    // The activity clock has millisecond resolution.
    std::thread::sleep(Duration::from_millis(2));
    std::fs::write(release, "")?;
    assert_eq!(drain(held).body, "done");
    assert_eq!(stamp("state=idle handled=1 "), active);
    assert_eq!(
        drain(submit(srv.addr, req("/?probe=count"))?).body,
        "runs=1"
    );
    assert!(stamp("state=idle handled=2 ") > active);
    Ok(())
}

/// Runs stateless HTTP head, body, error, interim, header flattening, and `getInfo()` checks against one `verbs-worker.php` pool.
#[test]
fn verbs_and_head_contract() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php")).spawn();

    let cases = [
        ("implicit 200 on first writeBody", "/", 200, "state=false"),
        (
            "double head throws HeadAlreadyWrittenError",
            "/?probe=double-head",
            201,
            "double-head:Rapira\\Http\\Exception\\HeadAlreadyWrittenError;\
             interim-after-final:Rapira\\Http\\Exception\\HeadAlreadyWrittenError",
        ),
        (
            "status range and header validation throw ValueError",
            "/?probe=value-errors",
            200,
            "range:99;range:600;name;value;shape;intkey;item",
        ),
        (
            "empty non-eos chunk does not commit head",
            "/?probe=empty-chunk",
            404,
            "body",
        ),
        (
            "interim 1xx head leaves final head open",
            "/?probe=interim",
            200,
            "after-interim finalized=false",
        ),
        (
            "buffered chunks concatenate",
            "/?probe=chunks",
            200,
            "one-mid=false",
        ),
        (
            "writeHead after chunk throws and leaves head unchanged",
            "/?probe=head-after-chunk",
            200,
            "partial|locked",
        ),
        (
            "getInfo counts outstanding active unit",
            "/?probe=info",
            200,
            "pending=0 active=1",
        ),
    ];
    for (name, query, want_status, want_body) in cases {
        let StatusBody { status, body } = drain(submit(srv.addr, req(query))?);
        assert_eq!((status, body.as_str()), (want_status, want_body), "{name}");
    }

    let resp = drain_resp(submit(srv.addr, req("/?probe=multi"))?);
    let head = resp.head.as_ref().expect("head committed");
    assert_eq!(head.status, 200);
    let multi: Vec<&HeaderValue> = head.headers.get_all("x-multi").iter().collect();
    assert_eq!(multi, ["a", "b"], "one field line per list value, in order");
    assert_eq!(resp.header("x-ref").as_deref(), Some("r1"));
    assert_eq!(resp.header("x-vref").as_deref(), Some("c1"));
    Ok(())
}

/// `isCancelled()` and `isFinalized()` report false for a live unit inside a method that gets the unit as a call argument.
#[test]
fn state_verbs_report_a_live_unit_inside_a_method() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Dispatcher,
        fixture("dispatcher/method-exchange-worker.php"),
    )
    .spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(
        (status, body.as_str()),
        (200, "cancelled=false finalized=false")
    );
    Ok(())
}

/// A second finalizing verb after the unit sealed throws `AlreadyFinalizedError`; the sealed response is untouched.
#[test]
fn double_finalize_throws_already_finalized() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php"))
        .json_log()
        .spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/?probe=double-finalize"))?);
    assert_eq!((status, body.as_str()), (200, "first"));

    srv.stop();

    let records = server_log::app_contexts(&srv.log_file(), "double-finalize");
    assert_eq!(records.len(), 1, "one throw record (got {records:?})");
    assert!(
        records[0].contains(r#""class":"Rapira\\Exception\\AlreadyFinalizedError""#),
        "wrong exception class: {:?}",
        records[0]
    );
    Ok(())
}

/// Verb edges: `tryReceive()` returns null and `receive(0)` throws `TimeoutException` when another unit is open and the intake is empty, a timeout below -1 is `\ValueError` with the argument message, and `writeHead()` after eos is `HeadAlreadyWrittenError`.
#[test]
fn verb_edges_throw_their_documented_classes() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php"))
        .json_log()
        .spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/?probe=verb-edges"))?);
    assert_eq!(
        (status, body.as_str()),
        (
            200,
            r"try-null;Rapira\Exception\TimeoutException;ValueError: Rapira\Internal\Http\Dispatcher::receive(): Argument #1 ($timeout) must be greater than or equal to -1"
        )
    );
    srv.stop();

    let records = server_log::app_contexts(&srv.log_file(), "head-after-eos");
    assert_eq!(records.len(), 1, "one throw record (got {records:?})");
    assert!(
        records[0].contains(r#""class":"Rapira\\Http\\Exception\\HeadAlreadyWrittenError""#),
        "wrong exception class: {:?}",
        records[0]
    );
    Ok(())
}

/// The success paths of the polling verbs. A unit comes out of `tryReceive()`, and after a `mode=timed` request it comes out of `receive(1s)`.
#[test]
fn try_and_timed_receive_serve_units() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/poll-worker.php")).spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/one"))?);
    assert_eq!((status, body.as_str()), (200, "served-by=try target=/one"));

    let StatusBody { status, body } = drain(submit(srv.addr, req("/two?mode=timed"))?);
    assert_eq!(
        (status, body.as_str()),
        (200, "served-by=try target=/two?mode=timed")
    );

    let StatusBody { status, body } = drain(submit(srv.addr, req("/three"))?);
    assert_eq!(
        (status, body.as_str()),
        (200, "served-by=timed target=/three")
    );
    Ok(())
}

/// 101 is the exception to the 1xx interim rule. It commits as the final head and blocks a later `writeHead()`.
/// The plugin cannot forward a final 1xx, so the client gets a 502 with no body.
#[test]
fn writehead_101_commits_as_final() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php"))
        .json_log()
        .spawn();
    let resp = drain_resp(submit(srv.addr, req("/?probe=upgrade"))?);

    assert_eq!(resp.status(), 502);
    assert!(resp.body.is_empty(), "1xx carries no body");
    // Panics when the second writeHead() does not throw HeadAlreadyWrittenError.
    server_log::wait_app_record(&srv.log_file(), "101-locked");
    Ok(())
}

/// A lost Exchange fails that unit only. The plugin answers 500, and the worker serves the next unit.
#[test]
fn lost_exchange_fails_that_unit_only() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php")).spawn();

    let resp = drain_resp(submit(srv.addr, req("/?probe=lose"))?);
    assert_eq!(
        (
            resp.status(),
            resp.body.as_slice(),
            resp.truncated,
            resp.ended
        ),
        (500, &b""[..], false, true),
        "a lost unit is failed by the plugin with a complete 500"
    );

    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(
        (status, body.as_str()),
        (200, "state=false"),
        "the worker must keep serving after a lost unit"
    );
    Ok(())
}

/// A unit that ends with the cycle is a worker death, not a lost unit. The reply closes with no head, so the plugin answers 502 and not the 500 of a lost unit.
#[test]
fn bailout_with_unit_out_dies_unsent() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php")).spawn();

    let resp = drain_resp(submit(srv.addr, req("/?probe=bail-with-unit"))?);
    assert_eq!(
        (resp.status(), resp.ended, resp.truncated),
        (502, true, false),
        "a cycle-death loss must get no head from PHP"
    );

    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(
        (status, body.as_str()),
        (200, "state=false"),
        "the recycled worker must keep serving"
    );
    slot_line(&srv, "state=idle handled=2 errors=1 recycles=1 ");
    Ok(())
}

/// An Exchange lost after the head reached the wire cannot become a 500. The plugin ends the stream truncated, so the client detects the loss.
#[test]
fn lost_mid_stream_exchange_truncates() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php")).spawn();

    let resp = drain_resp(submit(srv.addr, req("/?probe=lose-mid"))?);
    assert_eq!(resp.status(), 200, "the committed head stands");
    assert_eq!(resp.body, b"partial");
    assert!(resp.truncated, "the cut must be visible to the client");

    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!((status, body.as_str()), (200, "state=false"));
    Ok(())
}

const BOUNDARY: &str = "rapira-test-boundary";

/// One part of a multipart/form-data body: its header lines and its content.
struct Part<'a> {
    headers: &'a str,
    content: &'a str,
}

/// A POST of a multipart/form-data body.
fn multipart(uri: &str, parts: &[Part<'_>]) -> http::Request<Vec<u8>> {
    let mut body = String::new();
    for Part { headers, content } in parts {
        body += &format!("--{BOUNDARY}\r\n{headers}\r\n\r\n{content}\r\n");
    }
    body += &format!("--{BOUNDARY}--\r\n");
    let mut rq = req(uri);
    *rq.method_mut() = Method::POST;
    rq.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_str(&format!("multipart/form-data; boundary={BOUNDARY}")).unwrap(),
    );
    *rq.body_mut() = body.into_bytes();
    rq
}

/// A dispatcher pool over `fixture` that spools file parts under `uploads` in the scratch dir.
fn uploads_server(fixture_name: &str) -> Server {
    Spawn::http(Mode::Dispatcher, fixture(fixture_name))
        .http_extra("[http.uploads]\ndir = \"uploads\"")
        .spawn()
}

/// A lost unit that holds a plugin-parsed multipart body must unlink its spool as soon as the exchange ends.
#[test]
fn lost_multipart_unit_unlinks_its_spool() -> anyhow::Result<()> {
    let srv = uploads_server("dispatcher/verbs-worker.php");

    let rq = multipart(
        "/?probe=lose",
        &[Part {
            headers: "content-disposition: form-data; name=\"f\"; filename=\"a.bin\"",
            content: "PAYLOAD",
        }],
    );
    let StatusBody { status, body } = drain(submit(srv.addr, rq)?);
    assert_eq!(
        (status, body.as_str()),
        (500, ""),
        "the plugin fails the unit"
    );
    assert_eq!(
        spooled_files(&srv),
        Vec::<PathBuf>::new(),
        "dropping the exchange must unlink the spooled file"
    );
    Ok(())
}

/// `exit()` after serving must end as `Cycle::Recycle` and must not count as a boot failure. The worker runs the entrypoint again.
#[test]
fn exit_after_serving_recycles_the_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php")).spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/?probe=exit"))?);
    assert_eq!((status, body.as_str()), (200, "bye"));

    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(
        (status, body.as_str()),
        (200, "state=false"),
        "the worker must re-run the script after exit()"
    );
    Ok(())
}

/// HEAD answers with the GET status, and a 204 head stays 204 when PHP writes a body after it. HTTP framing keeps both bodies empty on the wire.
/// The host computes no content-length from the dropped bytes.
/// https://www.rfc-editor.org/rfc/rfc9112#section-6.3
/// https://www.rfc-editor.org/rfc/rfc9110#section-8.6
#[test]
fn head_and_204_drop_the_body() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php")).spawn();

    let mut head_rq = req("/");
    *head_rq.method_mut() = Method::HEAD;
    let resp = drain_resp(submit(srv.addr, head_rq)?);
    assert_eq!(resp.status(), 200, "HEAD keeps the GET head");
    assert_eq!(resp.content_length, None, "HEAD gets no computed length");

    let resp = drain_resp(submit(srv.addr, req("/?probe=head204"))?);
    assert_eq!(resp.status(), 204);
    assert_eq!(resp.content_length, None, "a 204 has no content-length");
    Ok(())
}

/// The `Rapira\Http\Request` field mapping: per-line headers, the absolute-form `$target`, `$authority`, synthesized `$uri`, socket-typed addresses, null `$tls`, and the receive stamp.
#[test]
fn request_fields_reach_php() -> anyhow::Result<()> {
    const TARGET: &str = "http://example.test/path%2Fa?x=1";
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/request-worker.php")).spawn();

    // A raw socket, so the test knows the client address that PHP gets as the remote property.
    let stream = TcpStream::connect(srv.addr)?;
    stream.set_read_timeout(Some(READ))?;
    let remote = stream.local_addr()?;
    let request = format!(
        "GET {TARGET} HTTP/1.1\r\n\
         host: example.test\r\n\
         x-probe: alpha\r\n\
         x-probe: beta\r\n\
         123: numeric\r\n\
         a: solo\r\n\
         -: dash\r\n\
         -1: neg\r\n\
         content-length: 5\r\n\
         connection: close\r\n\
         \r\n\
         hello"
    );
    let StatusBody { status, body } = raw_exchange(stream, request.as_bytes())?;
    assert_eq!(status, 200, "body: {body:?}");
    let target_hex = format!(
        "target-hex={}",
        TARGET
            .bytes()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let remote_detail = format!("remote-detail={remote}");
    let server_detail = format!("server-detail={}", srv.addr);
    for line in [
        "method=GET",
        "uri=http://example.test/path%2Fa?x=1",
        &target_hex,
        "authority='example.test'",
        "protocol=HTTP/1.1",
        "x-probe=alpha|beta",
        "h123=numeric",
        "h-single=solo",
        "h-dash=dash",
        "h-neg=neg",
        "memo-same=true",
        "body=hello",
        "remote=Rapira\\InetAddress",
        &remote_detail,
        "server=Rapira\\InetAddress",
        &server_detail,
        "tls=NULL",
        "received-at-positive=true",
        "readonly-request=Cannot modify readonly property Rapira\\Http\\Request::$method",
        "readonly-remote=Cannot modify readonly property Rapira\\InetAddress::$ip",
    ] {
        assert!(body.contains(line), "missing {line:?} in {body:?}");
    }

    let StatusBody { status, body } = drain(submit(srv.addr, req("/again"))?);
    assert_eq!(status, 200, "body: {body:?}");
    assert!(
        body.contains("memo-same=true"),
        "fresh memo on the new unit"
    );
    Ok(())
}

#[test]
fn first_request_access_after_finalization_keeps_the_body() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/late-request.php")).spawn();
    let mut post = req("/late?x=%2F");
    *post.method_mut() = Method::POST;
    *post.body_mut() = (0..=u8::MAX).cycle().take(262_144).collect();
    post.body_mut().extend_from_slice(b"\xff\0!");
    let sealed = drain_resp(submit(srv.addr, post)?);
    assert_eq!(
        (sealed.status(), sealed.body.as_slice()),
        (200, &b"sealed\n"[..])
    );
    let late = drain_resp(submit(srv.addr, req("/next"))?);
    assert_eq!(late.status(), 200);
    let saved: serde_json::Value = serde_json::from_slice(&late.body)?;
    assert_eq!(
        saved,
        serde_json::json!({
            "final": true, "same": true, "method": "POST", "target": "/late?x=%2F",
            "uri": "http://localhost/late?x=%2F", "length": 262147,
            "sha256": "a6236f3d7af8393a1dcfb51f3c913cecc839339c641c580f80dd43723141b7f9"
        })
    );
    Ok(())
}

/// The protocol spelling that the plugin stamps, and the no-authority `$uri` fallback to the server socket. Only an HTTP/1.0 request may omit Host.
#[test]
fn plugin_stamped_fields_pass_through() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/request-worker.php"))
        .http_extra("server_name = \"public.example\"\nserver_port = 8443")
        .spawn();

    let mut rq = req("/p");
    *rq.version_mut() = Version::HTTP_10;
    rq.headers_mut().remove(HOST);
    let StatusBody { status, body } = drain(submit(srv.addr, rq)?);
    assert_eq!(status, 200);
    let uri = format!("uri=http://{}/p", srv.addr);
    for line in ["protocol=HTTP/1.0", "authority=NULL", &uri] {
        assert!(body.contains(line), "missing {line:?} in {body:?}");
    }
    Ok(())
}

/// The UnixAddress arms: an unnamed peer and a path-carrying listener.
#[test]
fn unix_address_arms_reach_php() -> anyhow::Result<()> {
    let sock = std::env::temp_dir().join(format!("rapira-e2e-{}.sock", std::process::id()));
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/request-worker.php"))
        .http_listen(ListenAddr::Unix(sock.clone()))
        .http_extra("server_name = \"unix.example\"\nserver_port = 8080")
        .spawn();

    // An unbound client socket, so the server gets no peer path. HTTP/1.0 with no Host takes the $uri fallback.
    let stream = UnixStream::connect(&sock)?;
    stream.set_read_timeout(Some(READ))?;
    let StatusBody { status, body } = raw_exchange(stream, b"GET / HTTP/1.0\r\n\r\n")?;
    drop(srv);
    std::fs::remove_file(&sock).ok();

    assert_eq!(status, 200, "body: {body:?}");
    let server_detail = format!("server-detail='{}'", sock.display());
    for line in [
        "remote=Rapira\\UnixAddress",
        "remote-detail=NULL",
        "server=Rapira\\UnixAddress",
        &server_detail,
        "uri=http://unix.example:8080/",
        "readonly-remote=Cannot modify readonly property Rapira\\UnixAddress::$path",
    ] {
        assert!(body.contains(line), "missing {line:?} in {body:?}");
    }
    Ok(())
}

/// An asterisk-form target collapses `$uri` to the authority root.
#[test]
fn uri_synthesis_covers_asterisk_form() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/request-worker.php")).spawn();

    let mut rq = req("*");
    *rq.method_mut() = Method::OPTIONS;
    rq.headers_mut()
        .insert(HOST, HeaderValue::from_str(&srv.addr.to_string())?);
    let StatusBody { status, body } = drain(submit(srv.addr, rq)?);
    assert_eq!(status, 200);
    let uri = format!("uri=http://{}/", srv.addr);
    for line in ["method=OPTIONS", &uri, "target-hex=2a"] {
        assert!(body.contains(line), "missing {line:?} in {body:?}");
    }
    Ok(())
}

/// A plugin-parsed Multipart reaches PHP as the object graph, and seal() unlinks the spool when the exchange finalizes.
#[test]
fn multipart_body_reaches_php_and_spools_die_at_seal() -> anyhow::Result<()> {
    let srv = uploads_server("dispatcher/multipart-worker.php");

    let rq = multipart(
        "/",
        &[
            Part {
                headers: "content-disposition: form-data; name=\"note\"",
                content: "hello",
            },
            Part {
                headers: "content-disposition: form-data; name=\"f\"; filename=\"a.bin\"\r\n\
                          content-type: application/octet-stream",
                content: "PAYLOAD",
            },
        ],
    );
    let StatusBody { status, body } = drain(submit(srv.addr, rq)?);
    assert_eq!(status, 200, "body: {body:?}");
    for line in [
        "class=Rapira\\Http\\Multipart",
        "counts=1/1",
        "field0=note=hello",
        "field0-cd=true",
        "file0=f:a.bin:7:PAYLOAD",
        "file0-type='application/octet-stream'",
    ] {
        assert!(body.contains(line), "missing {line:?} in {body:?}");
    }
    assert_eq!(
        spooled_files(&srv),
        Vec::<PathBuf>::new(),
        "seal() must unlink the spool"
    );
    Ok(())
}

/// Two fields and two files. The graph must pair each part with its own headers, spool path and size by index.
#[test]
fn multipart_parts_stay_index_aligned() -> anyhow::Result<()> {
    let srv = uploads_server("dispatcher/multipart-worker.php");

    let rq = multipart(
        "/",
        &[
            Part {
                headers: "content-disposition: form-data; name=\"one\"",
                content: "1",
            },
            Part {
                headers: "content-disposition: form-data; name=\"two\"",
                content: "22",
            },
            Part {
                headers: "content-disposition: form-data; name=\"fa\"; filename=\"a.bin\"",
                content: "AAA",
            },
            Part {
                headers: "content-disposition: form-data; name=\"fb\"; filename=\"b.bin\"",
                content: "BBBBB",
            },
        ],
    );
    let StatusBody { status, body } = drain(submit(srv.addr, rq)?);
    assert_eq!(status, 200, "body: {body:?}");
    for line in [
        "counts=2/2",
        "field0=one=1",
        "field1=two=22",
        "file0=fa:a.bin:3:AAA",
        "file1=fb:b.bin:5:BBBBB",
    ] {
        assert!(body.contains(line), "missing {line:?} in {body:?}");
    }
    assert_eq!(
        spooled_files(&srv),
        Vec::<PathBuf>::new(),
        "seal unlinks both"
    );
    Ok(())
}

/// hyper delivers a 1 MiB body in several frames, so the parse reads a file part across the frame boundaries. PHP must get the same field values and file bytes that the client sent.
#[test]
fn multipart_file_part_across_frames_keeps_its_bytes() -> anyhow::Result<()> {
    let srv = uploads_server("dispatcher/multipart-worker.php");

    let file = patterned(1 << 20);
    let mut body = format!(
        "--{BOUNDARY}\r\ncontent-disposition: form-data; name=\"a\"\r\n\r\none\r\n\
         --{BOUNDARY}\r\ncontent-disposition: form-data; name=\"f\"; filename=\"p.bin\"\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(&file);
    body.extend_from_slice(
        format!(
            "\r\n--{BOUNDARY}\r\ncontent-disposition: form-data; name=\"b\"\r\n\r\ntwo\r\n--{BOUNDARY}--\r\n"
        )
        .as_bytes(),
    );
    let mut rq = req("/");
    *rq.method_mut() = Method::POST;
    rq.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_str(&format!("multipart/form-data; boundary={BOUNDARY}"))?,
    );
    *rq.body_mut() = body;
    let resp = drain_resp(submit(srv.addr, rq)?);
    let text = resp.body_string();
    assert_eq!(resp.status(), 200, "body: {text:.300}");
    for line in ["counts=2/1", "field0=a=one", "field1=b=two"] {
        assert!(text.contains(line), "missing {line:?} in {text:.300}");
    }
    let prefix = b"file0=f:p.bin:1048576:";
    let at = resp
        .body
        .windows(prefix.len())
        .position(|w| w == prefix)
        .with_context(|| format!("no file line in {text:.300}"))?;
    let echoed = &resp.body[at + prefix.len()..];
    assert!(
        echoed.starts_with(&file) && echoed.get(file.len()) == Some(&b'\n'),
        "the echoed file bytes differ from the sent bytes"
    );
    Ok(())
}

/// The file parts of a multipart body are in the spool directory. A queued upload must reserve only the rest of its body in the 64 MiB body budget of the pool, so three queued uploads with a file part of 22 MiB each get their responses.
#[test]
fn queued_uploads_leave_the_body_budget_free() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/held-worker.php"))
        .json_log()
        .http_extra(
            "max_body_size_mb = 32\n[http.uploads]\ndir = \"uploads\"\nmax_file_size_mb = 32",
        )
        .spawn();
    let release = srv.dir.join("release");
    let uri = format!("/?release={}", release.display());
    // The first unit holds the only worker, so each upload waits in the queue.
    let held = submit(srv.addr, req(&uri))?;
    server_log::wait_app_record(&srv.log_file(), "held");
    let content = "x".repeat(22 << 20);
    let mut uploads = Vec::new();
    for _ in 0..3 {
        let part = Part {
            headers: "content-disposition: form-data; name=\"f\"; filename=\"a.bin\"",
            content: &content,
        };
        uploads.push(submit(srv.addr, multipart(&uri, &[part]))?);
    }
    pool_line(&srv, "http", "pending=3 ");
    std::fs::write(release, "")?;
    assert_eq!(drain(held).body, "done");
    for upload in uploads {
        let done = StatusBody {
            status: 200,
            body: "done".to_owned(),
        };
        assert_eq!(drain(upload), done);
    }
    Ok(())
}

#[test]
fn multipart_field_limit_precedes_a_later_chunk_error() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/multipart-worker.php"))
        .http_extra("[http.uploads]\ndir = \"uploads\"\nmax_field_size_kb = 1")
        .spawn();
    let field = Part {
        headers: "content-disposition: form-data; name=\"x\"",
        content: &"x".repeat(1025),
    };
    let body = multipart("/", &[field]).into_body();
    let mut request = format!(
        "POST / HTTP/1.1\r\nHost: e2e\r\nTransfer-Encoding: chunked\r\n\
         Content-Type: multipart/form-data; boundary={BOUNDARY}\r\n\r\n{:x}\r\n",
        body.len()
    )
    .into_bytes();
    request.extend(body);
    request.extend_from_slice(b"\r\nzz\r\n");
    let mut conn = crate::harness::Conn::open(srv.addr, READ)?;
    conn.send(&request)?;
    assert_eq!(conn.read_head(READ)?.status, 413);
    Ok(())
}

/// The parse outcomes that the client sees: a file part between two fields keeps document order, an empty filename makes a file part, a file part of 300 KiB reaches PHP complete, an empty name is a 400, and a field over the limit after a file part is a 413.
/// Part header names keep the case that the client sent, and the values of one name keep their line order (contract FormField and UploadedFile `$headers`).
/// No spool file outlives its request, also when a later part rejects the body after a file part was spooled.
#[test]
fn multipart_parse_outcomes_leave_no_spool_file() -> anyhow::Result<()> {
    struct Case<'a> {
        name: &'static str,
        parts: Vec<Part<'a>>,
        status: u16,
        lines: &'static [&'static str],
    }
    // max_field_size_kb = 1, so a field of 1025 bytes is over the limit.
    let long = "x".repeat(1025);
    let big = "y".repeat(300 << 10);
    let cases = [
        Case {
            name: "file part between two fields",
            parts: vec![
                Part {
                    headers: "content-disposition: form-data; name=\"a\"",
                    content: "one",
                },
                Part {
                    headers: "content-disposition: form-data; name=\"f\"; filename=\"x.bin\"\r\n\
                              content-type: application/octet-stream",
                    content: "PAYLOAD",
                },
                Part {
                    headers: "content-disposition: form-data; name=\"b\"",
                    content: "two",
                },
            ],
            status: 200,
            lines: &[
                "counts=2/1",
                "field0=a=one",
                "field1=b=two",
                "file0=f:x.bin:7:PAYLOAD",
                "file0-type='application/octet-stream'",
                "file0-cd=true",
            ],
        },
        Case {
            name: "empty filename",
            parts: vec![Part {
                headers: "content-disposition: form-data; name=\"f\"; filename=\"\"",
                content: "",
            }],
            status: 200,
            lines: &["counts=0/1", "file0=f::0:"],
        },
        Case {
            name: "empty name",
            parts: vec![Part {
                headers: "content-disposition: form-data; name=\"\"",
                content: "v",
            }],
            status: 400,
            lines: &[],
        },
        Case {
            name: "file part of 300 KiB",
            parts: vec![Part {
                headers: "content-disposition: form-data; name=\"f\"; filename=\"big.bin\"",
                content: &big,
            }],
            status: 200,
            lines: &["counts=0/1", "file0=f:big.bin:307200:yyyy"],
        },
        Case {
            name: "field over the limit after a file part",
            parts: vec![
                Part {
                    headers: "content-disposition: form-data; name=\"f\"; filename=\"a\"",
                    content: "DATA",
                },
                Part {
                    headers: "content-disposition: form-data; name=\"x\"",
                    content: &long,
                },
            ],
            status: 413,
            lines: &[],
        },
        Case {
            name: "two spellings of one part header name stay two keys",
            parts: vec![Part {
                headers: "content-disposition: form-data; name=\"f\"; filename=\"a.txt\"\r\n\
                          Content-Type: a/b\r\n\
                          content-type: c/d",
                content: "z",
            }],
            status: 200,
            lines: &[r#""Content-Type":["a/b"],"content-type":["c/d"]"#],
        },
        Case {
            name: "three lines of one part header keep their order",
            parts: vec![Part {
                headers: "content-disposition: form-data; name=\"v\"\r\n\
                          x-a: 3\r\n\
                          x-b: z\r\n\
                          x-a: 1\r\n\
                          x-a: 2",
                content: "w",
            }],
            status: 200,
            lines: &[r#""x-a":["3","1","2"],"x-b":["z"]"#],
        },
        // A browser sends '\' raw, https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#multipart/form-data-encoding-algorithm
        // php-src unescapes only \\ and \", https://github.com/php/php-src/blob/php-8.5.8/main/rfc1867.c#L495
        Case {
            name: "backslash inside filename",
            parts: vec![Part {
                headers: r#"content-disposition: form-data; name="f"; filename="a\b.txt""#,
                content: "x",
            }],
            status: 200,
            lines: &["counts=0/1", r"file0=f:a\b.txt:1:x"],
        },
        Case {
            name: "backslash inside name",
            parts: vec![Part {
                headers: r#"content-disposition: form-data; name="a\b""#,
                content: "v",
            }],
            status: 200,
            lines: &["counts=1/0", r"field0=a\b=v"],
        },
        Case {
            name: "escaped backslash inside filename",
            parts: vec![Part {
                headers: r#"content-disposition: form-data; name="f"; filename="a\\b.txt""#,
                content: "x",
            }],
            status: 200,
            lines: &["counts=0/1", r"file0=f:a\b.txt:1:x"],
        },
        Case {
            name: "escaped quote inside filename",
            parts: vec![Part {
                headers: r#"content-disposition: form-data; name="f"; filename="a\"b.txt""#,
                content: "x",
            }],
            status: 200,
            lines: &["counts=0/1", r#"file0=f:a"b.txt:1:x"#],
        },
    ];

    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/multipart-worker.php"))
        .http_extra("[http.uploads]\ndir = \"uploads\"\nmax_field_size_kb = 1")
        .spawn();
    for case in cases {
        let StatusBody { status, body } = drain(submit(srv.addr, multipart("/", &case.parts))?);
        assert_eq!(status, case.status, "{}: {body:?}", case.name);
        for line in case.lines {
            assert!(
                body.contains(line),
                "{}: missing {line:?} in {body:?}",
                case.name
            );
        }
        assert_eq!(
            spooled_files(&srv),
            Vec::<PathBuf>::new(),
            "{}: no spool file may outlive the request",
            case.name
        );
    }
    Ok(())
}

fn held_upload_server(config: &str) -> Server {
    Spawn::http(Mode::Dispatcher, fixture("dispatcher/held-worker.php"))
        .http_extra(config)
        .json_log()
        .spawn()
}

/// At boot the server removes the spool directory of a process that died with an upload in progress. It keeps directories for live processes and unrelated names.
#[test]
fn spool_sweep_removes_only_dead_pid_dirs() -> anyhow::Result<()> {
    struct Case {
        name: String,
        kept: bool,
    }
    let uploads = scratch_dir();
    let config = format!("[http.uploads]\ndir = \"{}\"", uploads.display());
    let mut first = held_upload_server(&config);
    let release = first.dir.join("release");
    let upload = submit(
        first.addr,
        multipart(
            &format!("/?release={}", release.display()),
            &[Part {
                headers: "content-disposition: form-data; name=\"f\"; filename=\"a.bin\"",
                content: "PAYLOAD",
            }],
        ),
    )?;
    server_log::wait_app_record(&first.log_file(), "held");
    let stale = format!("rapira-spool-{}", first.pid());
    assert_eq!(std::fs::read_dir(uploads.join(&stale))?.count(), 1);
    signal(first.pid(), libc::SIGKILL);
    first.wait_exit(READ).context("server did not exit")?;
    drop(upload);
    // A server outside our PID namespace can own a directory with no visible process.
    let locked = format!("{stale}-1");
    let abandoned = format!("{stale}-2");
    let outside = scratch_dir();
    std::fs::write(outside.join("keep"), b"outside")?;
    std::fs::create_dir_all(uploads.join(&abandoned).join("nested"))?;
    std::fs::write(uploads.join(&abandoned).join("nested/item"), b"stale")?;
    std::os::unix::fs::symlink(outside.as_ref(), uploads.join(&abandoned).join("escape"))?;
    let cases = [
        Case {
            name: locked.clone(),
            kept: true,
        },
        Case {
            name: abandoned,
            kept: false,
        },
        Case {
            name: stale,
            kept: false,
        },
        Case {
            name: format!("rapira-spool-{}", std::process::id()),
            kept: true,
        },
        Case {
            name: "other-dir".to_owned(),
            kept: true,
        },
        Case {
            name: "rapira-spool-".to_owned(),
            kept: true,
        },
        Case {
            name: "rapira-spool-x".to_owned(),
            kept: true,
        },
        Case {
            name: "rapira-spool-0".to_owned(),
            kept: true,
        },
        Case {
            name: "rapira-spool--5".to_owned(),
            kept: true,
        },
    ];
    for case in &cases {
        if case.kept {
            std::fs::create_dir(uploads.join(&case.name))?;
        }
    }

    let owner = std::fs::File::open(uploads.join(&locked))?;
    owner.lock_shared()?;
    std::fs::write(uploads.join(&locked).join("active"), b"payload")?;

    let next = Spawn::http(Mode::Dispatcher, fixture("dispatcher/multipart-worker.php"))
        .http_extra(&config)
        .spawn();
    for case in &cases {
        assert_eq!(
            uploads.join(&case.name).exists(),
            case.kept,
            "{}",
            case.name
        );
    }
    assert_eq!(
        std::fs::read(uploads.join(locked).join("active"))?,
        b"payload"
    );
    assert_eq!(std::fs::read(outside.join("keep"))?, b"outside");
    drop(next);
    Ok(())
}

/// Two servers can share an upload base. A stop removes only the directory that the server locked.
#[test]
fn concurrent_upload_servers_own_separate_directories() -> anyhow::Result<()> {
    let uploads = scratch_dir();
    let config = format!("[http.uploads]\ndir = \"{}\"", uploads.display());
    let start = || held_upload_server(&config);
    let [mut first, mut second] = std::thread::scope(|scope| {
        let peer = scope.spawn(start);
        [start(), peer.join().unwrap()]
    });
    let dir = |srv: &Server| uploads.join(format!("rapira-spool-{}", srv.pid()));
    let first_dir = dir(&first);
    let second_dir = dir(&second);
    let peer = std::fs::File::open(&first_dir).context("open first server's spool directory")?;
    assert!(matches!(
        peer.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(peer);
    first.stop();
    assert!(!first_dir.exists());
    let part = Part {
        headers: "content-disposition: form-data; name=f; filename=a",
        content: "payload",
    };
    let release = second.dir.join("release");
    let uri = format!("/?release={}", release.display());
    let reply = submit(second.addr, multipart(&uri, std::slice::from_ref(&part)))?;
    server_log::wait_app_record(&second.log_file(), "held");
    let only_entry = |dir: &Path| -> anyhow::Result<PathBuf> {
        let mut entries =
            std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))?;
        let path = entries.next().context("missing upload entry")??.path();
        assert!(entries.next().is_none(), "extra entry in {}", dir.display());
        Ok(path)
    };
    let subdir = only_entry(&second_dir)?;
    let file = only_entry(&subdir)?;
    assert_eq!(std::fs::read(&file)?, b"payload");

    // A replacement server can use the same file name while PHP holds the first upload.
    let moved = uploads.join("moved");
    let outside = scratch_dir();
    std::fs::write(outside.join("keep"), b"outside")?;
    std::fs::rename(&second_dir, &moved)?;
    std::fs::create_dir_all(moved.join("nested"))?;
    std::fs::write(moved.join("nested/leftover"), b"stale")?;
    std::os::unix::fs::symlink(outside.as_ref(), moved.join("escape"))?;
    std::fs::create_dir_all(&subdir)?;
    std::fs::write(&file, b"keep")?;
    std::fs::write(release, "")?;
    assert_eq!(drain(reply).body, "done");
    let next = drain(submit(second.addr, multipart(&uri, &[part]))?);
    assert_eq!(next.status, 500);
    second.stop();
    assert_eq!(std::fs::read(&file)?, b"keep");
    assert!(!moved.join(file.strip_prefix(&second_dir)?).exists());
    assert_eq!(
        std::fs::read_dir(&moved)?.count(),
        0,
        "locked spool directory must clear its children via its descriptor"
    );
    assert_eq!(std::fs::read(outside.join("keep"))?, b"outside");
    Ok(())
}

/// A same-PID spool collision retries with suffix `-1` and keeps the colliding entry. The server removes the claimed directory on stop.
#[test]
fn spool_prepare_retries_same_pid_collisions_and_reports_io_errors() -> anyhow::Result<()> {
    use std::net::SocketAddr;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command, Stdio};

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    enum Collision {
        File,
        Symlink,
        LockedDir,
    }
    struct Case {
        name: &'static str,
        collision: Collision,
    }
    let cases = [
        Case {
            name: "regular file at primary spool name",
            collision: Collision::File,
        },
        Case {
            name: "symlink at primary spool name",
            collision: Collision::Symlink,
        },
        Case {
            name: "locked directory at primary spool name",
            collision: Collision::LockedDir,
        },
    ];

    for case in cases {
        let dir = scratch_dir();
        let uploads = dir.join("uploads");
        std::fs::create_dir(&uploads)?;
        let script = fixture("dispatcher/multipart-worker.php");
        std::fs::copy(fixture("ini/shared/php.ini"), dir.join("php.ini"))?;
        let cfg = dir.join("rapira.toml");
        std::fs::write(
            &cfg,
            format!(
                "[log]\nlevel = \"info\"\n[http]\nlisten = \"127.0.0.1:0\"\n[http.uploads]\ndir = \"{}\"\n[http.pool]\nentrypoint = \"{}\"\nmode = \"dispatcher\"\nworkers = 1\n",
                uploads.display(),
                script.display()
            ),
        )?;
        let log_path = dir.join("server.log");
        let log_file = std::fs::File::create(&log_path)?;
        let log_err = log_file.try_clone()?;

        let shell_cmd = match case.collision {
            Collision::File => r#"printf 'keep' > "$1/rapira-spool-$$" && exec "$2" serve "$3""#,
            Collision::Symlink => {
                r#"ln -s /nonexistent "$1/rapira-spool-$$" && exec "$2" serve "$3""#
            }
            Collision::LockedDir => {
                r#"mkdir "$1/rapira-spool-$$" && printf '%s' "$$" > "$1/pid.tmp" && mv "$1/pid.tmp" "$1/pid" && while [ ! -f "$1/go" ]; do sleep 0.05; done && exec "$2" serve "$3""#
            }
        };

        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(shell_cmd)
            .arg("sh")
            .arg(&uploads)
            .arg(rapira_bin())
            .arg(&cfg)
            .current_dir(dir.as_ref())
            .env("PHPRC", dir.as_ref())
            .env_remove("RUST_LOG")
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .spawn()
            .context(case.name)?;
        let mut guard = ChildGuard(child);
        let pid = guard.0.id();

        let _holder = if matches!(case.collision, Collision::LockedDir) {
            let pid_file = uploads.join("pid");
            let ready = poll(BOOT, || pid_file.exists().then_some(()));
            assert!(
                ready.is_some(),
                "{}: timed out waiting for pid file",
                case.name
            );
            let primary = uploads.join(format!("rapira-spool-{pid}"));
            let owner = std::fs::File::open(&primary)?;
            owner.lock_shared()?;
            std::fs::write(uploads.join("go"), "")?;
            Some(owner)
        } else {
            None
        };

        let addr: SocketAddr = poll(BOOT, || {
            if let Ok(Some(status)) = guard.0.try_wait() {
                let text = std::fs::read_to_string(&log_path).unwrap_or_default();
                panic!("{}: server exited early ({status})\n{text}", case.name);
            }
            let text = std::fs::read_to_string(&log_path).ok()?;
            for line in text.lines() {
                if let Some((_, rest)) = line.split_once("http: listening on ")
                    && let Ok(addr) = rest.trim().parse::<SocketAddr>()
                {
                    return Some(addr);
                }
            }
            None
        })
        .unwrap_or_else(|| {
            let text = std::fs::read_to_string(&log_path).unwrap_or_default();
            panic!("{}: server did not listen\n{text}", case.name);
        });

        let fallback = uploads.join(format!("rapira-spool-{pid}-1"));
        assert!(
            fallback.is_dir(),
            "{}: expected {}",
            case.name,
            fallback.display()
        );
        let StatusBody { status, body } = drain(submit(
            addr,
            multipart(
                "/",
                &[Part {
                    headers: "content-disposition: form-data; name=\"f\"; filename=\"a.txt\"",
                    content: "OK",
                }],
            ),
        )?);
        assert_eq!(status, 200, "{}: {body:?}", case.name);
        assert!(
            body.contains("file0=f:a.txt:2:OK"),
            "{}: {body:?}",
            case.name
        );

        signal(pid, libc::SIGQUIT);
        let exit = poll(BOOT, || guard.0.try_wait().transpose()).and_then(Result::ok);
        assert_eq!(exit.and_then(|s| s.code()), Some(EXIT_OK), "{}", case.name);
        assert!(
            !fallback.exists(),
            "{}: fallback spool dir must be removed on exit",
            case.name
        );
        let primary = uploads.join(format!("rapira-spool-{pid}"));
        assert!(
            std::fs::symlink_metadata(&primary).is_ok(),
            "{}: colliding entry must stay untouched",
            case.name
        );
    }

    // Real IO error when uploads base is blocked by a regular file.
    let blocked = scratch_dir();
    let blocker = blocked.join("uploads-file");
    std::fs::write(&blocker, b"not a dir")?;
    let Exited { status, log } =
        Spawn::http(Mode::Dispatcher, fixture("dispatcher/multipart-worker.php"))
            .http_extra(&format!("[http.uploads]\ndir = \"{}\"", blocker.display()))
            .boot_failure();
    assert_eq!(status.code(), Some(1), "blocked uploads dir:\n{log}");
    assert!(
        log.contains("creating http.uploads.dir"),
        "blocked uploads dir:\n{log}"
    );

    // Real IO error when uploads base is read-only (root bypasses directory mode bits).
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let ro_root = scratch_dir();
        let ro = ro_root.join("readonly");
        std::fs::create_dir(&ro)?;
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500))?;
        let Exited { status, log } =
            Spawn::http(Mode::Dispatcher, fixture("dispatcher/multipart-worker.php"))
                .http_extra(&format!("[http.uploads]\ndir = \"{}\"", ro.display()))
                .boot_failure();
        let _ = std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700));
        assert_eq!(status.code(), Some(1), "readonly uploads dir:\n{log}");
        assert!(
            log.contains("creating spool dir"),
            "readonly uploads dir:\n{log}"
        );
    }
    Ok(())
}

/// A malformed or over-limit multipart body gets its answer before dispatch and never reaches PHP; an accepted body reaches PHP raw. Sources: RFC 7578 (multipart/form-data needs a boundary), RFC 9110 §8.3 (content-type is a singleton field).
#[test]
fn rejected_bodies_never_reach_php() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        method: &'static str,
        content_type: &'static [&'static str],
        body: Vec<u8>,
        /// None when the request reaches PHP with `body` unparsed.
        status: Option<u16>,
    }
    const MULTIPART: &str = "multipart/form-data; boundary=B";
    const EVIL: &str = "multipart/form-data; boundary=EVIL";
    let smuggled =
        b"--EVIL\r\ncontent-disposition: form-data; name=a\r\n\r\n1\r\n--EVIL--".to_vec();
    let cases = [
        Case {
            name: "multipart without a boundary line",
            method: "POST",
            content_type: &[MULTIPART],
            body: b"no boundary here".to_vec(),
            status: Some(400),
        },
        Case {
            name: "two boundary parameters with different values",
            method: "POST",
            content_type: &["multipart/form-data; boundary=B; Boundary=C"],
            body: b"--B--\r\n".to_vec(),
            status: Some(400),
        },
        Case {
            name: "duplicate parameters in a file part media type",
            method: "POST",
            content_type: &[MULTIPART],
            body: b"--B\r\nContent-Disposition: form-data; name=f; filename=a\r\nContent-Type: text/plain; charset=utf-8; CHARSET=ascii\r\n\r\nx\r\n--B--".to_vec(),
            status: Some(400),
        },
        Case {
            name: "file part over max_file_size",
            method: "POST",
            content_type: &[MULTIPART],
            body: [
                &b"--B\r\ncontent-disposition: form-data; name=f; filename=a\r\n\r\n"[..],
                &vec![b'x'; 1024 * 1024 + 1],
                b"\r\n--B--",
            ]
            .concat(),
            status: Some(413),
        },
        Case {
            name: "file parts over max_files",
            method: "POST",
            content_type: &[MULTIPART],
            body: b"--B\r\ncontent-disposition: form-data; name=f; filename=a\r\n\r\nx\r\n--B\r\ncontent-disposition: form-data; name=g; filename=b\r\n\r\ny\r\n--B--".to_vec(),
            status: Some(413),
        },
        Case {
            name: "empty multipart body",
            method: "POST",
            content_type: &[MULTIPART],
            body: Vec::new(),
            status: None,
        },
        Case {
            name: "plain body that looks like multipart",
            method: "POST",
            content_type: &["text/plain"],
            body: b"--B\r\nnot really\r\n--B--".to_vec(),
            status: None,
        },
        Case {
            name: "1 MiB patterned octet-stream body",
            method: "POST",
            content_type: &["application/octet-stream"],
            body: patterned(1 << 20),
            status: None,
        },
        Case {
            name: "get",
            method: "GET",
            content_type: &[],
            body: Vec::new(),
            status: None,
        },
        Case {
            name: "empty body with a repeated multipart line",
            method: "POST",
            content_type: &["text/plain", EVIL],
            body: Vec::new(),
            status: Some(400),
        },
        Case {
            name: "plain line before a repeated multipart line",
            method: "POST",
            content_type: &["text/plain", EVIL],
            body: smuggled.clone(),
            status: Some(400),
        },
        Case {
            name: "multipart line before a repeated plain line",
            method: "POST",
            content_type: &[EVIL, "text/plain"],
            body: smuggled,
            status: Some(400),
        },
    ];

    // The file limit is whole MiB, so the over-limit file part is one byte over 1 MiB.
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/echo-loop-worker.php"))
        .http_extra("[http.uploads]\ndir = \"uploads\"\nmax_file_size_mb = 1\nmax_files = 1")
        .spawn();
    let mut accepted = 0;
    for case in cases {
        let mut rq = req("/");
        *rq.method_mut() = case.method.parse::<Method>()?;
        for line in case.content_type {
            rq.headers_mut()
                .append(CONTENT_TYPE, HeaderValue::from_static(line));
        }
        *rq.body_mut() = case.body.clone();
        let resp = drain_resp(submit(srv.addr, rq)?);
        let body = resp.body_string();
        assert_eq!(
            resp.status(),
            case.status.unwrap_or(200),
            "{}: {body:.300}",
            case.name
        );
        if case.status.is_none() {
            // echo-loop-worker.php cannot print a parsed Multipart, so a parsed body fails the status check above.
            // A byte compare, because the lossy text maps each non-UTF-8 byte of a body to the same U+FFFD.
            let mut want = format!("method={} body=", case.method).into_bytes();
            want.extend_from_slice(&case.body);
            assert!(resp.body == want, "{}: {body:.300}", case.name);
            accepted += 1;
        }
    }
    slot_line(&srv, &format!("handled={accepted} "));
    Ok(())
}

/// Empty multipart requests without a boundary reach PHP raw under both Content-Length: 0 and chunked framing; non-empty and repeated-header requests still answer 400.
#[test]
fn empty_chunked_multipart_without_boundary_reaches_php() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        raw: &'static [u8],
        want_status: u16,
    }
    let cases = [
        Case {
            name: "empty chunked multipart without boundary reaches php",
            raw: b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n",
            want_status: 200,
        },
        Case {
            name: "empty content-length 0 multipart without boundary reaches php",
            raw: b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            want_status: 200,
        },
        Case {
            name: "non-empty chunked multipart without boundary returns 400",
            raw: b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nbody\r\n0\r\n\r\n",
            want_status: 400,
        },
        Case {
            name: "empty chunked repeated multipart content-type returns 400",
            raw: b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/plain\r\nContent-Type: multipart/form-data\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n",
            want_status: 400,
        },
    ];

    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/echo-loop-worker.php"))
        .http_extra("[http.uploads]\ndir = \"uploads\"")
        .spawn();
    let timeout = Duration::from_secs(10);

    for case in cases {
        let mut conn = crate::harness::Conn::open(srv.addr, timeout)?;
        conn.send(case.raw)?;
        let head = conn.read_head(timeout)?;
        assert_eq!(
            head.status,
            case.want_status,
            "{}\n{}",
            case.name,
            crate::harness::diagnostics(&srv)
        );
    }
    Ok(())
}

/// `getInfo()` reports the `server_name` and `server_port` of the `http` section. These are the configured values, or else `localhost` and the listen port.
#[test]
fn get_info_reports_the_server_identity() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        http_extra: &'static str,
        want_name: &'static str,
        /// `None` for the listen port.
        want_port: Option<u16>,
    }
    let cases = [
        Case {
            name: "defaults",
            http_extra: "",
            want_name: "localhost",
            want_port: None,
        },
        Case {
            name: "configured",
            http_extra: "server_name = \"app.example\"\nserver_port = 8443",
            want_name: "app.example",
            want_port: Some(8443),
        },
    ];

    for case in cases {
        let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php"))
            .http_extra(case.http_extra)
            .spawn();
        let want_port = case.want_port.unwrap_or(srv.addr.port());
        let StatusBody { status, body } = drain(submit(srv.addr, req("/?probe=server"))?);
        assert_eq!(
            (status, body),
            (200, format!("name={} port={want_port}", case.want_name)),
            "{}",
            case.name
        );
    }
    Ok(())
}

/// Every worker reads the server identity at boot, before its first `receive()`. The first boot of each worker sees the configured values, and no boot fails on them.
#[test]
fn get_info_reports_the_server_identity_at_boot() -> anyhow::Result<()> {
    let workers = 16;
    let mut srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("lifecycle/boot-identity-worker.php"),
    )
    .workers(workers)
    .json_log()
    .spawn();
    let want = format!("name=localhost port={}", srv.addr.port());
    // A failed boot runs again after a short wait, so a worker whose first boot failed still logs a record in this window.
    let booted = poll(Duration::from_secs(15), || {
        let results = server_log::app_results(&srv.log_file(), "boot-identity");
        (results.len() >= workers).then_some(results)
    });
    srv.stop();
    let failed: Vec<String> = server_log::app_records(&srv.log_file())
        .php_messages
        .into_iter()
        .filter(|m| m.contains("serverName failed"))
        .collect();
    assert_eq!(
        failed,
        Vec::<String>::new(),
        "boots that failed on serverName()"
    );
    let booted = booted.context("every worker logs its boot identity")?;
    assert!(
        booted.iter().all(|r| *r == want),
        "want {want:?} from every boot, got {booted:?}"
    );
    Ok(())
}

// ---- streaming (stream-worker.php): the frame protocol past the buffered one-shot

/// `flush()` puts the head on the wire while the body is still 300ms away.
#[test]
fn flush_puts_the_head_on_the_wire_before_eos() -> anyhow::Result<()> {
    let _srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/stream-worker.php"))
        .json_log()
        .spawn();
    let mut rx = submit(_srv.addr, req("/?probe=flush-park"))?;

    let first = poll(Duration::from_secs(5), || match rx.try_recv() {
        Ok(frame) => Some(frame),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => None,
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
            panic!("worker died before flushing")
        }
    })
    .expect("flush never reached the stream");
    let Frame::Head {
        head,
        content_length,
        ..
    } = first
    else {
        panic!("the first frame must be the flushed head");
    };
    assert_eq!(head.status, 200);
    assert_eq!(content_length, None, "flush costs the computed length");
    assert!(
        matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ),
        "no body before the worker wakes"
    );

    let mut body = Vec::new();
    let mut ended = false;
    while let Some(frame) = rx.blocking_recv() {
        match frame {
            Frame::Chunk(b) => body.extend_from_slice(&b),
            Frame::End { truncated, .. } => {
                assert!(!truncated);
                ended = true;
                break;
            }
            _ => {}
        }
    }
    assert!(ended, "the stream must end cleanly");
    assert_eq!(body, b"after");
    Ok(())
}

/// Stateless streaming, declared-length under-run, and writeTrailers() checks share one `stream-worker.php` boot.
#[test]
fn stream_and_trailers_contract() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/stream-worker.php"))
        .json_log()
        .spawn();

    let resp = drain_resp(submit(srv.addr, req("/?probe=chunks"))?);
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.content_length, None);
    assert_eq!(resp.body_string(), "one,two,three");
    assert!(resp.ended && !resp.truncated);

    let resp = drain_resp(submit(srv.addr, req("/?probe=declared-cl"))?);
    assert_eq!(resp.content_length, Some(10));
    assert_eq!(resp.body_string(), "abc");
    assert!(resp.truncated, "the client must see the under-run");

    let resp = drain_resp(submit(srv.addr, req("/?probe=trailers"))?);
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.body_string(), "chunk,");
    assert!(resp.ended && !resp.truncated);

    let resp = drain_resp(submit(srv.addr, req("/?probe=trailers-only"))?);
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.content_length, Some(0));
    assert!(resp.body.is_empty());

    let resp = drain_resp(submit(srv.addr, req("/?probe=trailers-no-head"))?);
    assert_eq!(resp.status(), 200, "the handler recovers with a body");
    assert_eq!(resp.body_string(), "caught");
    let ctx = server_log::wait_app_record(&srv.log_file(), "trailers-no-head");
    assert!(ctx.contains("HeadNotWrittenError"), "wrong class in {ctx}");

    let resp = drain_resp(submit(srv.addr, req("/?probe=trailers-forbidden"))?);
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.body_string(), "rejected");
    Ok(())
}

/// The prefix rule on an exceeded content-length: the fitting bytes are sent, the response completes per its declaration, the write throws.
/// HEAD drops the bytes but counts them toward the declared length, so the write throws as on GET.
#[test]
fn content_length_exceeded_sends_the_fitting_prefix() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        method: Method,
        body: &'static str,
    }
    let cases = [
        Case {
            name: "get",
            method: Method::GET,
            body: "01234",
        },
        Case {
            name: "head",
            method: Method::HEAD,
            body: "",
        },
    ];

    for case in cases {
        let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/stream-worker.php"))
            .json_log()
            .spawn();
        let mut rq = req("/?probe=cl-exceeded");
        *rq.method_mut() = case.method;
        let resp = drain_resp(submit(srv.addr, rq)?);

        assert_eq!(resp.status(), 200, "{}", case.name);
        assert_eq!(
            resp.content_length,
            Some(5),
            "{}: the declared length is honoured",
            case.name
        );
        assert_eq!(
            resp.body_string(),
            case.body,
            "{}: the surplus is not sent",
            case.name
        );
        assert!(
            resp.ended && !resp.truncated,
            "{}: complete per its declaration; keepalive survives",
            case.name
        );
        let ctx = server_log::wait_app_record(&srv.log_file(), "cl-exceeded");
        assert!(
            ctx.contains(r#"ContentLengthExceededError"#),
            "{}: wrong class in {ctx}",
            case.name
        );
    }
    Ok(())
}

/// When the client drops the receiver in the middle of a unit, the next write throws WorkDiscardedException. The unit then reports cancelled and finalized, and the worker keeps serving.
#[test]
fn dropped_client_discards_the_unit() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/stream-worker.php"))
        .json_log()
        .spawn();
    let log = srv.log_file();

    let rx = submit(srv.addr, req("/?probe=discard"))?;
    server_log::wait_app_record(&log, "discard-held");
    drop(rx);

    let ctx = server_log::wait_app_record(&log, "discard");
    assert!(
        ctx.contains("WorkDiscardedException"),
        "wrong class in {ctx}"
    );
    assert!(ctx.contains(r#""cancelled":true"#), "isCancelled in {ctx}");
    assert!(ctx.contains(r#""finalized":true"#), "isFinalized in {ctx}");

    let resp = drain_resp(submit(srv.addr, req("/?probe=chunks"))?);
    assert_eq!(resp.body_string(), "one,two,three");
    Ok(())
}

// ---- sendFile (stream-worker.php): plugin-streamed files

/// A dispatcher pool over stream-worker.php whose sendfile root is the scratch dir.
fn sendfile_server() -> Server {
    Spawn::http(Mode::Dispatcher, fixture("dispatcher/stream-worker.php"))
        .http_extra("[http.sendfile]\nroot = \".\"")
        .spawn()
}

/// Writes a payload into the sendfile root of `srv`.
fn sendfile_payload(srv: &Server) -> PathBuf {
    let path = srv.dir.join("payload");
    std::fs::write(&path, b"abcdefghijklmnopqrstuvwxyz").expect("write payload");
    path
}

fn with_path_header(query: &str, path: &Path) -> http::Request<Vec<u8>> {
    let mut rq = req(query);
    rq.headers_mut().append(
        "x-path",
        HeaderValue::try_from(path.to_string_lossy().into_owned()).unwrap(),
    );
    rq
}

/// Stateless sendFile probes (whole file, range slice, missing 404, escape 403, boundary/slice validation, and declared CL check) share one `sendfile_server()` boot.
#[test]
fn sendfile_stateless_contract() -> anyhow::Result<()> {
    let srv = sendfile_server();
    let payload = sendfile_payload(&srv);

    let resp = drain_resp(submit(
        srv.addr,
        with_path_header("/?probe=sendfile", &payload),
    )?);
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.content_length, Some(26));
    assert_eq!(resp.body, b"abcdefghijklmnopqrstuvwxyz");
    assert!(resp.ended && !resp.truncated);

    let resp = drain_resp(submit(
        srv.addr,
        with_path_header("/?probe=sendfile-slice", &payload),
    )?);
    assert_eq!(resp.status(), 206);
    assert_eq!(resp.content_length, Some(3));
    assert_eq!(resp.body, b"cde");

    let resp = drain_resp(submit(srv.addr, req("/?probe=sendfile-missing"))?);
    assert_eq!(resp.status(), 404);
    assert_eq!(resp.body_string(), "nope");

    let resp = drain_resp(submit(
        srv.addr,
        with_path_header("/?probe=sendfile-escape", Path::new("/etc/hosts")),
    )?);
    assert_eq!(resp.status(), 403);
    assert_eq!(resp.body_string(), "denied");

    // Validation and slice cases.
    let pattern: Vec<u8> = (0..600 * 1024).map(|i| (i % 251) as u8).collect();
    let patterned = srv.dir.join("patterned");
    std::fs::write(&patterned, &pattern)?;
    let link_in = srv.dir.join("link-in");
    std::os::unix::fs::symlink(&payload, &link_in)?;
    let link_out = srv.dir.join("link-out");
    std::os::unix::fs::symlink("/etc/hosts", &link_out)?;
    struct RangeCase {
        name: &'static str,
        path: PathBuf,
        query: &'static str,
        status: u16,
        body: Vec<u8>,
    }
    let range_cases = [
        RangeCase {
            name: "directory",
            path: srv.dir.clone(),
            query: "",
            status: 403,
            body: b"denied".to_vec(),
        },
        RangeCase {
            name: "offset past end",
            path: payload.clone(),
            query: "&offset=27",
            status: 403,
            body: b"denied".to_vec(),
        },
        RangeCase {
            name: "slice past end",
            path: payload.clone(),
            query: "&offset=20&length=10",
            status: 403,
            body: b"denied".to_vec(),
        },
        RangeCase {
            name: "escaping symlink",
            path: link_out,
            query: "",
            status: 403,
            body: b"denied".to_vec(),
        },
        RangeCase {
            name: "intra-root symlink",
            path: link_in,
            query: "",
            status: 200,
            body: b"abcdefghijklmnopqrstuvwxyz".to_vec(),
        },
        RangeCase {
            name: "slice over three plugin reads",
            path: patterned,
            query: "&offset=1024&length=540672",
            status: 200,
            body: pattern[1024..1024 + 528 * 1024].to_vec(),
        },
        RangeCase {
            name: "negative offset",
            path: payload.clone(),
            query: "&offset=-1",
            status: 400,
            body: br"ValueError: Rapira\Internal\Http\Exchange::sendFile(): Argument #2 ($offset) must be greater than or equal to 0".to_vec(),
        },
        RangeCase {
            name: "zero length",
            path: payload.clone(),
            query: "&length=0",
            status: 400,
            body: br"ValueError: Rapira\Internal\Http\Exchange::sendFile(): Argument #3 ($length) must be greater than or equal to 1".to_vec(),
        },
    ];
    for case in range_cases {
        let target = format!("/?probe=sendfile-range{}", case.query);
        let resp = drain_resp(submit(srv.addr, with_path_header(&target, &case.path))?);
        assert_eq!(resp.status(), case.status, "{}", case.name);
        assert!(
            resp.body == case.body,
            "{}: wrong body of {} byte(s)",
            case.name,
            resp.body.len()
        );
        if case.status == 200 {
            assert_eq!(
                resp.content_length,
                Some(case.body.len() as u64),
                "{}",
                case.name
            );
            assert!(resp.ended && !resp.truncated, "{}", case.name);
        }
    }

    let cl_cases = [
        ("whole file", "", b"fixed".as_slice()),
        (
            "slice longer than the length",
            "&offset=2&length=6",
            b"fixed",
        ),
        ("slice of the length", "&offset=2&length=5", b"cdefg"),
        ("rest of the file of the length", "&offset=21", b"vwxyz"),
    ];
    for (name, query, body) in cl_cases {
        let target = format!("/?probe=sendfile-over-cl{query}");
        let resp = drain_resp(submit(srv.addr, with_path_header(&target, &payload))?);
        assert_eq!(resp.status(), 200, "{name}");
        assert_eq!(resp.content_length, Some(5), "{name}");
        assert_eq!(resp.body, body, "{name}");
        assert!(resp.ended && !resp.truncated, "{name}");
    }
    Ok(())
}

/// A relative sendFile() path resolves against the cwd of PHP: the entrypoint directory at the app start, and the target of a chdir() after it.
/// Both directories hold a file with the same name, so the body tells which directory the path resolved against.
#[test]
fn sendfile_relative_path_follows_the_php_cwd() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        target: &'static str,
        body: &'static str,
    }
    let srv = sendfile_server();
    let entrypoint_dir = srv.dir.join("http");
    std::fs::create_dir(entrypoint_dir.join("nested"))?;
    std::fs::write(entrypoint_dir.join("same"), "entrypoint")?;
    std::fs::write(entrypoint_dir.join("nested/same"), "nested")?;
    // The app keeps its cwd across units, so the cases run in this order.
    let cases = [
        Case {
            name: "before chdir",
            target: "/?probe=sendfile-cwd",
            body: "entrypoint",
        },
        Case {
            name: "after chdir",
            target: "/?probe=sendfile-cwd&nested=1",
            body: "nested",
        },
    ];
    for case in cases {
        let resp = drain_resp(submit(srv.addr, req(case.target))?);
        assert_eq!(resp.status(), 200, "{}", case.name);
        assert_eq!(resp.body_string(), case.body, "{}", case.name);
    }
    Ok(())
}

/// A file that shrinks after sendFile() committed its slice ends the body with an error. The chunked body has no last chunk, and the plugin logs the cut. The bytes before the error are a prefix of the file up to the cut. The error gives hyper one flush pass, so a client that reads slowly can get fewer bytes than the file holds.
#[test]
fn sendfile_of_a_shrunken_file_ends_short() -> anyhow::Result<()> {
    const SIZE: u64 = 64 * 1024 * 1024;
    const CUT: u64 = 32 * 1024 * 1024;
    let srv = sendfile_server();
    let path = srv.dir.join("shrinking");
    // A sparse file, so the size costs no memory.
    std::fs::File::create(&path)?.set_len(SIZE)?;
    let marker = srv.dir.join("shrinking.shrunk");

    let mut stream = TcpStream::connect(srv.addr)?;
    stream.set_read_timeout(Some(READ))?;
    write!(
        stream,
        "GET /?probe=sendfile-shrink&to={CUT} HTTP/1.1\r\n\
         host: localhost\r\n\
         x-path: {}\r\n\
         connection: close\r\n\
         \r\n",
        path.display()
    )?;
    // The test reads nothing before the cut, so the socket buffers stop the plugin read far below CUT.
    poll(READ, || marker.exists().then_some(())).expect("the file was not cut");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("no response head")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200 "), "head: {head:?}");
    assert!(
        head.contains("\r\ntransfer-encoding: chunked"),
        "head: {head:?}"
    );
    let Dechunked {
        data: body,
        last_chunk,
    } = dechunk(&raw[split + 4..])?;
    assert!(
        body.len() as u64 <= CUT,
        "the body stops at the cut: {} bytes",
        body.len()
    );
    // The sparse file holds zeros only.
    assert!(
        body.iter().all(|&b| b == 0),
        "the body carries the file bytes"
    );
    assert!(!last_chunk, "a cut body must not end cleanly");
    assert!(
        wait_log_contains(&srv, "the file shrank mid-send", READ),
        "the plugin must log the cut"
    );
    Ok(())
}

/// `[http.sendfile].root` uses the same boot validation as `[http.static].root`: missing, unreadable, non-searchable, or non-directory roots refuse to boot.
#[test]
fn a_bad_sendfile_root_refuses_to_boot() {
    use std::os::unix::fs::PermissionsExt;
    enum Root {
        Missing,
        Dir(u32),
        File,
    }
    struct Case {
        name: &'static str,
        root: Root,
        log: &'static str,
    }
    let cases = [
        Case {
            name: "missing",
            root: Root::Missing,
            log: "is not accessible",
        },
        Case {
            name: "unreadable (000)",
            root: Root::Dir(0o000),
            log: "is not accessible",
        },
        Case {
            name: "no search permission (0400)",
            root: Root::Dir(0o400),
            log: "is not accessible",
        },
        Case {
            name: "not a directory",
            root: Root::File,
            log: "is not a directory",
        },
    ];
    for case in cases {
        let dir = crate::harness::scratch_dir();
        let root = dir.join("sendfile-root");
        match case.root {
            Root::Missing => {}
            Root::Dir(mode) => {
                std::fs::create_dir(&root).expect("create root");
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode))
                    .expect("chmod root");
            }
            Root::File => std::fs::write(&root, "x").expect("write file root"),
        }
        // Root bypasses permission checks; the permission rows cannot occur for that user.
        if std::fs::metadata(root.join(".")).is_ok() {
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755));
            continue;
        }
        let crate::harness::Exited { status, log } =
            Spawn::http(Mode::Dispatcher, fixture("dispatcher/stream-worker.php"))
                .http_extra(&format!("[http.sendfile]\nroot = \"{}\"", root.display()))
                .boot_failure();
        let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755));
        assert_eq!(status.code(), Some(1), "{}: {log}", case.name);
        assert!(
            log.contains("http.sendfile.root") && log.contains(case.log),
            "{}: {log}",
            case.name
        );
    }
}

/// The decoded data of a chunked body.
struct Dechunked {
    data: Vec<u8>,
    /// True if the last chunk arrived.
    last_chunk: bool,
}

/// Decodes the chunked body `raw`.
/// https://www.rfc-editor.org/rfc/rfc9112#section-7.1
fn dechunk(mut raw: &[u8]) -> anyhow::Result<Dechunked> {
    let mut data = Vec::new();
    while let Some(eol) = raw.windows(2).position(|w| w == b"\r\n") {
        let size = usize::from_str_radix(std::str::from_utf8(&raw[..eol])?, 16)?;
        if size == 0 {
            return Ok(Dechunked {
                data,
                last_chunk: true,
            });
        }
        raw = &raw[eol + 2..];
        data.extend_from_slice(&raw[..size.min(raw.len())]);
        if raw.len() < size + 2 {
            break;
        }
        raw = &raw[size + 2..];
    }
    Ok(Dechunked {
        data,
        last_chunk: false,
    })
}

#[test]
fn request_header_iterator_keeps_values() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        headers: &'static str,
        expected: &'static str,
    }
    let cases = [
        Case {
            name: "empty values and interleaved mixed case names",
            headers: "x-probe:\r\nx-other: unused\r\nX-Probe: middle\r\nx-probe:\r\n",
            expected: "x-probe=|middle|",
        },
        Case {
            name: "nine values in one list",
            headers: "x-probe: one\r\nx-probe: two\r\nx-probe: three\r\nx-probe: four\r\nx-probe: five\r\nx-probe: six\r\nx-probe: seven\r\nx-probe: eight\r\nx-probe: nine\r\n",
            expected: "x-probe=one|two|three|four|five|six|seven|eight|nine",
        },
    ];
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/request-worker.php")).spawn();
    for case in cases {
        let stream = TcpStream::connect(srv.addr)?;
        stream.set_read_timeout(Some(READ))?;
        let request = format!(
            "GET / HTTP/1.1\r\nHost: e2e\r\n{}Connection: close\r\n\r\n",
            case.headers
        );
        let StatusBody { status, body } = raw_exchange(stream, request.as_bytes())?;
        assert_eq!(status, 200, "{}: {body:?}", case.name);
        assert!(
            body.lines().any(|line| line == case.expected),
            "{}: {body:?}",
            case.name
        );
        assert!(
            body.lines().any(|line| line == "memo-same=true"),
            "{}: {body:?}",
            case.name
        );
    }
    Ok(())
}
