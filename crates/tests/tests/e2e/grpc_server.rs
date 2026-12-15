//! The rapira_grpc server over the wire, with `grpc/wire-worker.php` as the app: the three protocols, statuses and metadata, what PHP sees, deadlines, the plugin routes, and the drain.

use std::convert::Infallible;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::Method;
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rapira_net::ListenAddr;
use serde_json::{Value, json};
use tests::grpc::{
    Conn, ECHO_PATH, ERROR_INFO, Fields, HI, HI_FRAME, Response, WATCH_PATH, Wire, envelope,
    fields, status_bytes, status_details, web_trailers,
};
use tests::{fixture, server_log};

use crate::harness::{
    Spawn, calls, exited, fixture_path, http_raw, listen, logged_remote, plugin_error, scratch_dir,
    signal, stop, wait_log_contains,
};

/// Logs a `call` record for each call and answers as the request metadata asks.
fn wire_worker() -> PathBuf {
    fixture("grpc/wire-worker.php")
}

#[derive(Clone, Copy)]
enum On {
    Tcp,
    Unix,
}

/// Sources: PROTOCOL-HTTP2 (envelope, `grpc-status`, 12 for an unknown method or encoding), PROTOCOL-WEB (the 0x80 trailer frame), the Connect protocol (unary request, GET for no-side-effects methods, 404 for an unknown procedure, 501 for `unimplemented`), proto3 JSON, and the plugin README (gzip requests, 8 for a message over 4 MiB, UNIMPLEMENTED for a client-streaming method and for a unary request to a server-streaming method).
#[tokio::test]
async fn each_protocol_reaches_php_over_the_wire() {
    struct Case<'a> {
        name: &'static str,
        on: On,
        wire: Wire,
        method: Method,
        path: &'static str,
        headers: Fields,
        body: &'a [u8],
        status: u16,
        grpc_status: Option<&'static str>,
        content_type: Option<&'static str>,
        /// None skips the check.
        reply: Option<&'a [u8]>,
        /// The call reaches PHP.
        php: bool,
    }
    let grpc: Fields = &[("content-type", "application/grpc"), ("te", "trailers")];
    let cases = [
        Case {
            name: "grpc over h2c tcp",
            on: On::Tcp,
            wire: Wire::H2,
            method: Method::POST,
            path: ECHO_PATH,
            headers: grpc,
            body: HI_FRAME,
            status: 200,
            grpc_status: Some("0"),
            content_type: None,
            reply: Some(HI_FRAME),
            php: true,
        },
        Case {
            name: "grpc over h2c unix",
            on: On::Unix,
            wire: Wire::H2,
            method: Method::POST,
            path: ECHO_PATH,
            headers: grpc,
            body: HI_FRAME,
            status: 200,
            grpc_status: Some("0"),
            content_type: None,
            reply: Some(HI_FRAME),
            php: true,
        },
        Case {
            name: "grpc-web binary over http/1.1",
            on: On::Tcp,
            wire: Wire::Http1,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[("content-type", "application/grpc-web+proto")],
            body: HI_FRAME,
            status: 200,
            grpc_status: None,
            content_type: None,
            reply: Some(b"\x00\x00\x00\x00\x04\x0a\x02hi\x80\x00\x00\x00\x10grpc-status: 0\r\n"),
            php: true,
        },
        Case {
            name: "connect proto",
            on: On::Tcp,
            wire: Wire::Http1,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[("content-type", "application/proto")],
            body: HI,
            status: 200,
            grpc_status: None,
            content_type: Some("application/proto"),
            reply: Some(HI),
            php: true,
        },
        Case {
            name: "connect json",
            on: On::Tcp,
            wire: Wire::Http1,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[("content-type", "application/json")],
            body: br#"{"text":"hi"}"#,
            status: 200,
            grpc_status: None,
            content_type: Some("application/json"),
            reply: Some(br#"{"text":"hi"}"#),
            php: true,
        },
        Case {
            name: "connect get, idempotent",
            on: On::Tcp,
            wire: Wire::Http1,
            method: Method::GET,
            path: "/rapira.test.v1.EchoService/Get?encoding=json&message=%7B%22text%22%3A%22hi%22%7D",
            headers: &[],
            body: b"",
            status: 200,
            grpc_status: None,
            content_type: Some("application/json"),
            reply: Some(br#"{"text":"hi"}"#),
            php: true,
        },
        Case {
            name: "connect get, side effects",
            on: On::Tcp,
            wire: Wire::Http1,
            method: Method::GET,
            path: "/rapira.test.v1.EchoService/Echo?encoding=json&message=%7B%22text%22%3A%22hi%22%7D",
            headers: &[],
            body: b"",
            status: 405,
            grpc_status: None,
            content_type: None,
            reply: None,
            php: false,
        },
        Case {
            name: "client-streaming method",
            on: On::Tcp,
            wire: Wire::H2,
            method: Method::POST,
            path: "/rapira.test.v1.EchoService/Collect",
            headers: grpc,
            body: HI_FRAME,
            status: 200,
            grpc_status: Some("12"),
            content_type: None,
            reply: Some(b""),
            php: false,
        },
        Case {
            name: "connect unary on a server-streaming method",
            on: On::Tcp,
            wire: Wire::Http1,
            method: Method::POST,
            path: WATCH_PATH,
            headers: &[("content-type", "application/proto")],
            body: HI,
            status: 501,
            grpc_status: None,
            content_type: None,
            reply: None,
            php: false,
        },
        Case {
            name: "unlisted service",
            on: On::Tcp,
            wire: Wire::H2,
            method: Method::POST,
            path: "/rapira.test.v1.OtherService/Ping",
            headers: grpc,
            body: HI_FRAME,
            status: 200,
            grpc_status: Some("12"),
            content_type: None,
            reply: Some(b""),
            php: false,
        },
        Case {
            name: "unknown method over grpc",
            on: On::Tcp,
            wire: Wire::H2,
            method: Method::POST,
            path: "/x.Y/Z",
            headers: grpc,
            body: HI_FRAME,
            status: 200,
            grpc_status: Some("12"),
            content_type: None,
            reply: Some(b""),
            php: false,
        },
        Case {
            name: "unknown method over connect",
            on: On::Tcp,
            wire: Wire::Http1,
            method: Method::POST,
            path: "/x.Y/Z",
            headers: &[("content-type", "application/proto")],
            body: HI,
            status: 404,
            grpc_status: None,
            content_type: None,
            reply: None,
            php: false,
        },
        Case {
            name: "zstd request",
            on: On::Tcp,
            wire: Wire::H2,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[
                ("content-type", "application/grpc"),
                ("te", "trailers"),
                ("grpc-encoding", "zstd"),
            ],
            body: b"\x01\x00\x00\x00\x04\x28\xb5\x2f\xfd",
            status: 200,
            grpc_status: Some("12"),
            content_type: None,
            reply: Some(b""),
            php: false,
        },
        Case {
            name: "gzip request",
            on: On::Tcp,
            wire: Wire::H2,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[
                ("content-type", "application/grpc"),
                ("te", "trailers"),
                ("grpc-encoding", "gzip"),
            ],
            // HI compressed with gzip, in an envelope with the compressed flag.
            body: b"\x01\x00\x00\x00\x18\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xe3\x62\xca\xc8\x04\x00\x45\xd3\x37\xd4\x04\x00\x00\x00",
            status: 200,
            grpc_status: Some("0"),
            content_type: None,
            // PHP echoes the message that it got, so the uncompressed reply shows that PHP got HI.
            reply: Some(HI_FRAME),
            php: true,
        },
    ];

    let dir = scratch_dir();
    let on_tcp = Spawn::grpc(wire_worker()).json_log().spawn();
    let on_unix = Spawn::grpc(wire_worker())
        .grpc_listen(ListenAddr::Unix(dir.join("grpc.sock")))
        .json_log()
        .spawn();
    let tcp = listen(&on_tcp);
    let unix = listen(&on_unix);

    for case in cases {
        let (listen, srv) = match case.on {
            On::Tcp => (&tcp, &on_tcp),
            On::Unix => (&unix, &on_unix),
        };
        let before = calls(srv).len();
        let mut conn = Conn::open(listen, case.wire).await.expect("connect");
        let got = conn
            .send(case.method, case.path, case.headers, case.body)
            .await
            .unwrap_or_else(|e| panic!("{}: {e:#}", case.name));

        assert_eq!(got.status, case.status, "{}: {got:?}", case.name);
        assert_eq!(
            got.grpc_status(),
            case.grpc_status,
            "{}: {got:?}",
            case.name
        );
        if let Some(content_type) = case.content_type {
            assert_eq!(
                got.headers.get("content-type").map(|v| v.as_bytes()),
                Some(content_type.as_bytes()),
                "{}",
                case.name
            );
        }
        if let Some(reply) = case.reply {
            assert_eq!(&got.body[..], reply, "{}", case.name);
        }
        let remotes: Vec<Value> = calls(srv)[before..]
            .iter()
            .map(|call| call["remote"].clone())
            .collect();
        let want: Vec<Value> = if case.php {
            vec![json!(logged_remote(conn.peer))]
        } else {
            Vec::new()
        };
        assert_eq!(remotes, want, "{}: the calls that reached PHP", case.name);
    }

    stop(on_tcp).await;
    stop(on_unix).await;
}

/// The 4 MiB limit applies to the message after decompression. The envelope adds five wire bytes.
#[tokio::test]
async fn message_limit_excludes_the_envelope() -> anyhow::Result<()> {
    use flate2::{Compression, write::GzEncoder};
    use prost::Message;

    const LIMIT: usize = 4 * 1024 * 1024;
    struct Case {
        name: &'static str,
        len: usize,
        grpc_status: &'static str,
        connect_status: u16,
    }
    let cases = [
        Case {
            name: "one byte below the message limit",
            len: LIMIT - 1,
            grpc_status: "0",
            connect_status: 200,
        },
        Case {
            name: "exactly at the message limit",
            len: LIMIT,
            grpc_status: "0",
            connect_status: 200,
        },
        Case {
            name: "one byte above the message limit",
            len: LIMIT + 1,
            grpc_status: "8",
            connect_status: 429,
        },
    ];
    let srv = Spawn::grpc(fixture_path("grpc/echo-worker.php")).spawn();
    let addr = listen(&srv);
    let mut grpc = Conn::open(&addr, Wire::H2).await?;
    let mut http = Conn::open(&addr, Wire::Http1).await?;
    for case in cases {
        // EchoRequest.text is field one. Its length takes four varint bytes at this size.
        let message = "a".repeat(case.len - 5).encode_to_vec();
        assert_eq!(message.len(), case.len, "{}", case.name);
        let frame = envelope(&message);
        let got = grpc.grpc(ECHO_PATH, &[], &frame).await?;
        assert_eq!(
            got.grpc_status(),
            Some(case.grpc_status),
            "gRPC: {}",
            case.name
        );
        let web = http
            .send(
                Method::POST,
                ECHO_PATH,
                &[("content-type", "application/grpc-web+proto")],
                &frame,
            )
            .await?;
        assert_eq!(
            web_trailers(&web.body)["grpc-status"],
            case.grpc_status,
            "gRPC-Web: {}",
            case.name
        );
        let connect = http
            .send(
                Method::POST,
                ECHO_PATH,
                &[("content-type", "application/proto")],
                &message,
            )
            .await?;
        assert_eq!(
            connect.status, case.connect_status,
            "Connect: {}",
            case.name
        );
        if case.connect_status == 200 {
            assert!(got.body == frame, "gRPC body: {}", case.name);
            assert!(web.body.starts_with(&frame), "gRPC-Web body: {}", case.name);
            assert!(connect.body == message, "Connect body: {}", case.name);
        } else {
            assert_eq!(
                serde_json::from_slice::<Value>(&connect.body)?["code"],
                "resource_exhausted",
                "Connect error: {}",
                case.name
            );
        }
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(&message)?;
        let mut compressed = envelope(&gzip.finish()?);
        compressed[0] = 1;
        let got = grpc
            .grpc(ECHO_PATH, &[("grpc-encoding", "gzip")], &compressed)
            .await?;
        assert_eq!(
            got.grpc_status(),
            Some(case.grpc_status),
            "gzip: {}",
            case.name
        );
    }
    stop(srv).await;
    Ok(())
}

/// Sources: compression.md (a reply MAY use another compression or none), the grpc-go server (a reply uses the compressor of its request), the Connect protocol (Accept-Encoding for a unary reply), RFC 9110 section 12.5.5 (Vary), and the plugin README (gzip replies from 1 KiB).
#[tokio::test]
async fn reply_compression_follows_the_client() {
    struct Case<'a> {
        name: &'static str,
        wire: Wire,
        method: Method,
        path: &'a str,
        headers: Fields,
        body: &'a [u8],
        grpc_status: Option<&'static str>,
        /// gRPC and gRPC-Web: the Compressed-Flag of the reply message. Connect: `content-encoding: gzip`.
        compressed: bool,
        vary: Option<&'static str>,
    }
    // EchoRequest.text of 2048 bytes, over the 1 KiB that connect-rust compresses from.
    let large = [&[0x0a, 0x80, 0x10][..], &[b'a'; 2048]].concat();
    let large_frame = envelope(&large);
    // The same message compressed with gzip, in an envelope with the compressed flag.
    let large_gzip: &[u8] = b"\x01\x00\x00\x00\x25\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xe3\x6a\x10\x48\x1c\x05\xa3\x60\x14\x8c\x82\x51\x30\x0a\x46\xc1\x88\x03\x00\x93\x5d\xf0\xa7\x03\x08\x00\x00";
    let large_json = format!(r#"{{"text":"{}"}}"#, "a".repeat(2048));
    let get = format!(
        "/rapira.test.v1.EchoService/Get?encoding=json&message=%7B%22text%22%3A%22{}%22%7D",
        "a".repeat(2048)
    );
    let cases = [
        Case {
            name: "grpc, gzip accepted, plain request",
            wire: Wire::H2,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[
                ("content-type", "application/grpc"),
                ("te", "trailers"),
                ("grpc-accept-encoding", "gzip"),
            ],
            body: &large_frame,
            grpc_status: Some("0"),
            compressed: false,
            vary: None,
        },
        Case {
            name: "grpc, gzip request",
            wire: Wire::H2,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[
                ("content-type", "application/grpc"),
                ("te", "trailers"),
                ("grpc-encoding", "gzip"),
                ("grpc-accept-encoding", "gzip"),
            ],
            body: large_gzip,
            grpc_status: Some("0"),
            compressed: true,
            vary: None,
        },
        Case {
            name: "grpc-web, gzip accepted, identity request",
            wire: Wire::Http1,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[
                ("content-type", "application/grpc-web+proto"),
                ("grpc-encoding", "identity"),
                ("grpc-accept-encoding", "gzip"),
            ],
            body: &large_frame,
            grpc_status: Some("0"),
            compressed: false,
            vary: None,
        },
        Case {
            name: "grpc-web, gzip request",
            wire: Wire::Http1,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[
                ("content-type", "application/grpc-web+proto"),
                ("grpc-encoding", "gzip"),
                ("grpc-accept-encoding", "gzip"),
            ],
            body: large_gzip,
            grpc_status: Some("0"),
            compressed: true,
            vary: None,
        },
        Case {
            name: "connect proto, gzip accepted",
            wire: Wire::Http1,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[
                ("content-type", "application/proto"),
                ("accept-encoding", "gzip"),
            ],
            body: &large,
            grpc_status: None,
            compressed: true,
            vary: Some("accept-encoding"),
        },
        Case {
            name: "connect json, gzip not accepted",
            wire: Wire::Http1,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[("content-type", "application/json")],
            body: large_json.as_bytes(),
            grpc_status: None,
            compressed: false,
            vary: Some("accept-encoding"),
        },
        Case {
            name: "connect get, gzip accepted",
            wire: Wire::Http1,
            method: Method::GET,
            path: &get,
            headers: &[("accept-encoding", "gzip")],
            body: b"",
            grpc_status: None,
            compressed: true,
            vary: Some("accept-encoding"),
        },
        Case {
            name: "connect proto, reply under 1 KiB",
            wire: Wire::Http1,
            method: Method::POST,
            path: ECHO_PATH,
            headers: &[
                ("content-type", "application/proto"),
                ("accept-encoding", "gzip"),
            ],
            body: HI,
            grpc_status: None,
            compressed: false,
            vary: Some("accept-encoding"),
        },
    ];

    let srv = Spawn::grpc(wire_worker()).json_log().spawn();
    let tcp = listen(&srv);
    for case in cases {
        let mut conn = Conn::open(&tcp, case.wire).await.expect("connect");
        let got = conn
            .send(case.method, case.path, case.headers, case.body)
            .await
            .unwrap_or_else(|e| panic!("{}: {e:#}", case.name));
        assert_eq!(got.status, 200, "{}: {:?}", case.name, got.headers);
        let content_type = case
            .headers
            .iter()
            .find(|(name, _)| *name == "content-type")
            .map_or("", |(_, value)| *value);
        // gRPC-Web sends the status in the trailer frame of the body.
        let web = (content_type == "application/grpc-web+proto").then(|| web_trailers(&got.body));
        let grpc_status = match &web {
            Some(web) => web.get("grpc-status").and_then(|v| v.to_str().ok()),
            None => got.grpc_status(),
        };
        assert_eq!(grpc_status, case.grpc_status, "{}", case.name);
        let compressed = if content_type.starts_with("application/grpc") {
            got.body.first() == Some(&1)
        } else {
            got.headers
                .get("content-encoding")
                .is_some_and(|v| v == "gzip")
        };
        assert_eq!(
            compressed, case.compressed,
            "{}: {:?}",
            case.name, got.headers
        );
        assert_eq!(
            got.headers.get("vary").map(|v| v.as_bytes()),
            case.vary.map(str::as_bytes),
            "{}",
            case.name
        );
    }
    stop(srv).await;
}

/// Sources: PROTOCOL-HTTP2 and PROTOCOL-WEB (the status fields, `grpc-status-details-bin`, Response-Headers without a status field), the Connect protocol (error codes, unpadded base64 detail values, `trailer-` fields of a unary response). connectrpc adds `type.googleapis.com/` to a bare name, so gRPC keeps a type URL whole and Connect sends the bare name.
#[tokio::test]
async fn statuses_and_metadata_encode_per_protocol() {
    struct Case {
        name: &'static str,
        /// PHP fails the call with NOT_FOUND and a detail of this type URL. With None, PHP echoes the message. In both cases, PHP also sets the header `x-h` and the trailers `x-t` and `x-b-bin`.
        fails_with: Option<&'static str>,
        wire: Wire,
        content_type: &'static str,
        body: &'static [u8],
        status: u16,
        headers: Fields,
        /// The status fields: HTTP trailers for gRPC, the 0x80 frame for gRPC-Web.
        trailers: Fields,
        /// The type URL of the detail that `grpc-status-details-bin` carries. None when the response has no such field.
        details: Option<&'static str>,
        /// None skips the check.
        reply: Option<&'static [u8]>,
    }
    const ACME: &str = "example.com/acme.Detail";
    let failed: Fields = &[
        ("grpc-status", "5"),
        ("grpc-message", "no invoice"),
        ("x-t", "w"),
        ("x-b-bin", "AQI"),
    ];
    let succeeded: Fields = &[("grpc-status", "0"), ("x-t", "w"), ("x-b-bin", "AQI")];
    let connect_halves: Fields = &[
        ("x-h", "v"),
        ("trailer-x-t", "w"),
        ("trailer-x-b-bin", "AQI"),
    ];
    let cases = [
        Case {
            name: "grpc error",
            fails_with: Some(ERROR_INFO),
            wire: Wire::H2,
            content_type: "application/grpc",
            body: HI_FRAME,
            status: 200,
            headers: &[("x-h", "v")],
            trailers: failed,
            details: Some(ERROR_INFO),
            reply: Some(b""),
        },
        Case {
            name: "grpc-web error",
            fails_with: Some(ERROR_INFO),
            wire: Wire::Http1,
            content_type: "application/grpc-web+proto",
            body: HI_FRAME,
            status: 200,
            headers: &[("x-h", "v")],
            trailers: failed,
            details: Some(ERROR_INFO),
            reply: None,
        },
        Case {
            name: "connect error",
            fails_with: Some(ERROR_INFO),
            wire: Wire::Http1,
            content_type: "application/proto",
            body: HI,
            status: 404,
            headers: connect_halves,
            trailers: &[],
            details: None,
            reply: Some(
                br#"{"code":"not_found","message":"no invoice","details":[{"type":"google.rpc.ErrorInfo","value":"CgF4"}]}"#,
            ),
        },
        Case {
            name: "grpc keeps a custom type url whole",
            fails_with: Some(ACME),
            wire: Wire::H2,
            content_type: "application/grpc",
            body: HI_FRAME,
            status: 200,
            headers: &[("x-h", "v")],
            trailers: failed,
            details: Some(ACME),
            reply: Some(b""),
        },
        Case {
            name: "connect sends the bare type name",
            fails_with: Some(ACME),
            wire: Wire::Http1,
            content_type: "application/proto",
            body: HI,
            status: 404,
            headers: connect_halves,
            trailers: &[],
            details: None,
            reply: Some(
                br#"{"code":"not_found","message":"no invoice","details":[{"type":"acme.Detail","value":"CgF4"}]}"#,
            ),
        },
        Case {
            name: "grpc success",
            fails_with: None,
            wire: Wire::H2,
            content_type: "application/grpc",
            body: HI_FRAME,
            status: 200,
            headers: &[("x-h", "v")],
            trailers: succeeded,
            details: None,
            reply: Some(HI_FRAME),
        },
        Case {
            name: "grpc-web success",
            fails_with: None,
            wire: Wire::Http1,
            content_type: "application/grpc-web+proto",
            body: HI_FRAME,
            status: 200,
            headers: &[("x-h", "v")],
            trailers: succeeded,
            details: None,
            reply: None,
        },
        Case {
            name: "connect success",
            fails_with: None,
            wire: Wire::Http1,
            content_type: "application/proto",
            body: HI,
            status: 200,
            headers: connect_halves,
            trailers: &[],
            details: None,
            reply: Some(HI),
        },
    ];

    let srv = Spawn::grpc(wire_worker()).spawn();
    for case in cases {
        let mut conn = Conn::open(&listen(&srv), case.wire).await.expect("connect");
        let mut headers = vec![
            ("content-type", case.content_type),
            ("te", "trailers"),
            ("x-halves", "1"),
        ];
        headers.extend(case.fails_with.map(|url| ("x-fail", url)));
        let got = conn
            .send(Method::POST, ECHO_PATH, &headers, case.body)
            .await
            .unwrap_or_else(|e| panic!("{}: {e:#}", case.name));

        assert_eq!(got.status, case.status, "{}: {got:?}", case.name);
        let trailers = if case.content_type.starts_with("application/grpc-web") {
            web_trailers(&got.body)
        } else {
            got.trailers.clone()
        };
        for (name, want) in fields(case.headers).iter() {
            assert_eq!(
                got.headers.get(name),
                Some(want),
                "{}: {name}: {got:?}",
                case.name
            );
        }
        for name in ["grpc-status", "grpc-message"] {
            assert!(
                !got.headers.contains_key(name),
                "{}: {name} in the head: {got:?}",
                case.name
            );
        }
        for (name, want) in fields(case.trailers).iter() {
            assert_eq!(
                trailers.get(name),
                Some(want),
                "{}: {name}: {trailers:?}",
                case.name
            );
        }
        assert_eq!(
            status_details(&trailers),
            case.details.map(status_bytes),
            "{}",
            case.name
        );
        if let Some(reply) = case.reply {
            assert_eq!(
                &got.body[..],
                reply,
                "{}: {}",
                case.name,
                String::from_utf8_lossy(&got.body)
            );
        }
    }
    stop(srv).await;
}

/// Sources: the contract gRPC README (a lost call is a sanitized INTERNAL), PROTOCOL-HTTP2 (3 is INVALID_ARGUMENT, 13 INTERNAL) and the Connect protocol (the HTTP status of each code).
#[tokio::test]
async fn php_failures_map_to_statuses() {
    /// What the PHP side does with the call.
    enum PhpDoes {
        /// Drops the call without an outcome.
        Lose,
        /// Replies with the byte ff.
        ReplyFf,
        /// The call never reaches PHP.
        Unreached,
    }
    struct Case {
        name: &'static str,
        php: PhpDoes,
        wire: Wire,
        content_type: &'static str,
        body: &'static [u8],
        status: u16,
        grpc_status: Option<&'static str>,
        /// The `code` of a Connect error body.
        connect_code: Option<&'static str>,
        /// The `grpc-message` field or the Connect `message`. None skips the check.
        message: Option<&'static str>,
        /// None skips the check.
        reply: Option<&'static [u8]>,
    }
    let cases = [
        Case {
            name: "a lost call is internal",
            php: PhpDoes::Lose,
            wire: Wire::H2,
            content_type: "application/grpc",
            body: HI_FRAME,
            status: 200,
            grpc_status: Some("13"),
            connect_code: None,
            message: Some("internal error"),
            reply: Some(b""),
        },
        Case {
            name: "an undecodable reply is internal under json",
            php: PhpDoes::ReplyFf,
            wire: Wire::Http1,
            content_type: "application/json",
            body: br#"{"text":"hi"}"#,
            status: 500,
            grpc_status: None,
            connect_code: Some("internal"),
            message: Some("internal error"),
            reply: None,
        },
        Case {
            name: "an undecodable reply passes through under proto",
            php: PhpDoes::ReplyFf,
            wire: Wire::Http1,
            content_type: "application/proto",
            body: HI,
            status: 200,
            grpc_status: None,
            connect_code: None,
            message: None,
            reply: Some(&[0xff]),
        },
        Case {
            name: "malformed json never reaches php",
            php: PhpDoes::Unreached,
            wire: Wire::Http1,
            content_type: "application/json",
            body: b"{",
            status: 400,
            grpc_status: None,
            connect_code: Some("invalid_argument"),
            message: None,
            reply: None,
        },
    ];

    let srv = Spawn::grpc(wire_worker()).json_log().spawn();
    for case in cases {
        let before = calls(&srv).len();
        let mut conn = Conn::open(&listen(&srv), case.wire).await.expect("connect");
        let mut headers = vec![("content-type", case.content_type), ("te", "trailers")];
        match case.php {
            PhpDoes::Lose => headers.push(("x-reply", "none")),
            PhpDoes::ReplyFf => headers.push(("x-reply", "ff")),
            PhpDoes::Unreached => {}
        }
        let got = conn
            .send(Method::POST, ECHO_PATH, &headers, case.body)
            .await
            .unwrap_or_else(|e| panic!("{}: {e:#}", case.name));

        assert_eq!(got.status, case.status, "{}: {got:?}", case.name);
        assert_eq!(
            got.grpc_status(),
            case.grpc_status,
            "{}: {got:?}",
            case.name
        );
        if let Some(code) = case.connect_code {
            let body: Value = serde_json::from_slice(&got.body)
                .unwrap_or_else(|e| panic!("{}: {e}: {got:?}", case.name));
            assert_eq!(body["code"], code, "{}: {body}", case.name);
            if let Some(message) = case.message {
                assert_eq!(body["message"], message, "{}: {body}", case.name);
            }
        } else if let Some(message) = case.message {
            assert_eq!(got.grpc_message(), Some(message), "{}: {got:?}", case.name);
        }
        if let Some(reply) = case.reply {
            assert_eq!(&got.body[..], reply, "{}", case.name);
        }
        let reached = calls(&srv).len() - before;
        let want = usize::from(!matches!(case.php, PhpDoes::Unreached));
        assert_eq!(reached, want, "{}: the calls that reached PHP", case.name);
    }
    stop(srv).await;
}

/// Sources: the contract gRPC README (`Call\Context`), PROTOCOL-HTTP2 (`grpc-timeout`) and the Connect protocol (`connect-timeout-ms`).
#[tokio::test]
async fn request_facts_reach_php() {
    struct Case {
        name: &'static str,
        wire: Wire,
        content_type: &'static str,
        timeout: (&'static str, &'static str),
        body: &'static [u8],
        /// The `Call\Context::$protocol` value.
        protocol: &'static str,
    }
    let cases = [
        Case {
            name: "grpc",
            wire: Wire::H2,
            content_type: "application/grpc",
            timeout: ("grpc-timeout", "60S"),
            body: HI_FRAME,
            protocol: "grpc",
        },
        Case {
            name: "grpc-web",
            wire: Wire::Http1,
            content_type: "application/grpc-web+proto",
            timeout: ("grpc-timeout", "60S"),
            body: HI_FRAME,
            protocol: "grpc-web",
        },
        Case {
            name: "connect",
            wire: Wire::Http1,
            content_type: "application/proto",
            timeout: ("connect-timeout-ms", "60000"),
            body: HI,
            protocol: "connect",
        },
    ];

    let srv = Spawn::grpc(wire_worker()).json_log().spawn();
    for (seen, case) in cases.iter().enumerate() {
        let mut conn = Conn::open(&listen(&srv), case.wire).await.expect("connect");
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let headers = [
            ("content-type", case.content_type),
            ("te", "trailers"),
            ("x-a", "1"),
            case.timeout,
        ];
        let got = conn
            .send(Method::POST, ECHO_PATH, &headers, case.body)
            .await
            .unwrap_or_else(|e| panic!("{}: {e:#}", case.name));
        assert_eq!(got.status, 200, "{}: {got:?}", case.name);

        let calls = calls(&srv);
        assert_eq!(calls.len(), seen + 1, "{}: the call reached PHP", case.name);
        let call = &calls[seen];
        assert_eq!(
            call["method"], "rapira.test.v1.EchoService/Echo",
            "{}",
            case.name
        );
        assert_eq!(call["protocol"], case.protocol, "{}", case.name);
        assert_eq!(
            call["metadata"]["x-a"],
            json!(["1"]),
            "{}: {call}",
            case.name
        );
        let deadline = call["deadline"].as_f64();
        assert!(
            deadline.is_some_and(|d| d > wall + 50.0 && d < wall + 70.0),
            "{}: deadline {deadline:?} for a 60 s timeout at {wall}",
            case.name
        );
        assert_eq!(call["remote"], logged_remote(conn.peer), "{}", case.name);
    }
    stop(srv).await;
}

/// Sources: the contract gRPC README (the server enforces `Call\Context::$deadline`) and PROTOCOL-HTTP2 `grpc-timeout` (`200m` is 200 ms, status 4 is DEADLINE_EXCEEDED).
#[tokio::test]
async fn a_passed_deadline_drops_the_call() {
    let srv = Spawn::grpc(fixture("grpc/unary-worker.php"))
        .json_log()
        .spawn();
    let mut conn = Conn::open(&listen(&srv), Wire::H2).await.expect("connect");
    // PHP holds the call until the plugin drops it.
    let got = conn
        .grpc(ECHO_PATH, &[("grpc-timeout", "200m")], &envelope(b"cancel"))
        .await
        .unwrap();

    assert_eq!(got.grpc_status(), Some("4"), "{got:?}");
    let cancel: Value =
        serde_json::from_str(&server_log::wait_app_record(&srv.log_file(), "cancel")).unwrap();
    assert_eq!(
        cancel["cancelled"], true,
        "the call must be dropped: {cancel}"
    );
    stop(srv).await;
}

#[derive(Clone, Copy)]
struct TimeoutHeader<'a> {
    name: &'a str,
    value: &'a str,
}

/// Keep the request stream open after an optional first message.
async fn open_request(
    addr: std::net::SocketAddr,
    path: &str,
    timeout: Option<TimeoutHeader<'_>>,
    first: Option<Bytes>,
) -> anyhow::Result<http::Response<hyper::body::Incoming>> {
    struct Open(Option<Bytes>);
    impl Body for Open {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            match self.0.take() {
                Some(first) => Poll::Ready(Some(Ok(Frame::data(first)))),
                None => Poll::Pending,
            }
        }
    }

    let tcp = tokio::net::TcpStream::connect(addr).await?;
    let (mut send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tcp)).await?;
    tokio::spawn(conn);
    let mut req = http::Request::post(format!("http://localhost{path}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers");
    if let Some(header) = timeout {
        req = req.header(header.name, header.value);
    }
    Ok(send.send_request(req.body(Open(first))?).await?)
}

/// A request that announces a message and sends no byte of it ends at the configured deadline, on Connect over HTTP/1.1 and on gRPC over h2. Sources: the plugin README (`default_timeout_secs` is the timeout of a call that has none, `max_timeout_secs` reduces a longer client timeout to its value), the Connect protocol (`deadline_exceeded` is HTTP 504) and PROTOCOL-HTTP2 (status 4 is DEADLINE_EXCEEDED).
#[tokio::test]
async fn configured_timeouts_bound_a_stalled_request() {
    struct Case {
        name: &'static str,
        /// Http1 sends a Connect request, H2 a gRPC request.
        wire: Wire,
        /// The client timeout field.
        timeout: Option<TimeoutHeader<'static>>,
    }
    let cases = [
        Case {
            name: "connect, no client timeout",
            wire: Wire::Http1,
            timeout: None,
        },
        Case {
            name: "connect, client timeout above max_timeout_secs",
            wire: Wire::Http1,
            timeout: Some(TimeoutHeader {
                name: "connect-timeout-ms",
                value: "60000",
            }),
        },
        Case {
            name: "grpc, no client timeout",
            wire: Wire::H2,
            timeout: None,
        },
        Case {
            name: "grpc, client timeout above max_timeout_secs",
            wire: Wire::H2,
            timeout: Some(TimeoutHeader {
                name: "grpc-timeout",
                value: "60S",
            }),
        },
    ];

    let srv = Spawn::grpc(wire_worker())
        .grpc_extra("default_timeout_secs = 1\nmax_timeout_secs = 1")
        .json_log()
        .spawn();
    let ListenAddr::Tcp(addr) = listen(&srv) else {
        panic!("the grpc listener of Spawn::grpc is tcp");
    };
    for case in &cases {
        let started = Instant::now();
        match case.wire {
            Wire::Http1 => {
                let field = case.timeout.map_or(String::new(), |header| {
                    format!("{}: {}\r\n", header.name, header.value)
                });
                let request = format!(
                    "POST {ECHO_PATH} HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\nContent-Type: application/proto\r\nContent-Length: 10\r\n{field}\r\n"
                );
                let got = http_raw(addr, request.as_bytes(), Duration::from_secs(10))
                    .unwrap_or_else(|e| panic!("{}: {e}", case.name));
                assert_eq!(got.status, 504, "{}", case.name);
                let body = String::from_utf8_lossy(&got.body);
                assert!(
                    body.contains(r#""code":"deadline_exceeded""#),
                    "{}: {body}",
                    case.name
                );
            }
            Wire::H2 => {
                let got = tokio::time::timeout(Duration::from_secs(10), async {
                    let response = open_request(addr, ECHO_PATH, case.timeout, None).await?;
                    let (parts, body) = response.into_parts();
                    let collected = body.collect().await?;
                    anyhow::Ok(Response {
                        status: parts.status.as_u16(),
                        headers: parts.headers,
                        trailers: collected.trailers().cloned().unwrap_or_default(),
                        body: collected.to_bytes(),
                    })
                })
                .await
                .unwrap_or_else(|_| panic!("{}: no reply in 10 s", case.name))
                .unwrap_or_else(|e| panic!("{}: {e}", case.name));
                assert_eq!(got.grpc_status(), Some("4"), "{}: {got:?}", case.name);
            }
        }
        let elapsed = started.elapsed();
        // The deadline is 1 s. 5 s leaves time for a slow CI runner.
        assert!(
            (Duration::from_millis(900)..Duration::from_secs(5)).contains(&elapsed),
            "{}: took {elapsed:?}",
            case.name
        );
    }
    assert_eq!(calls(&srv), Vec::<Value>::new(), "no call reaches PHP");
    stop(srv).await;
}

const REFLECTION: &str = "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo";

/// Sources: `grpc/health/v1/health.proto` (`HealthCheckRequest.service` and `HealthCheckResponse.status` are field 1, SERVING is 1), `grpc/reflection/v1/reflection.proto` (`list_services` is field 7), and PROTOCOL-HTTP2 (12 for an unknown method).
#[tokio::test]
async fn health_and_reflection_answer_from_the_plugin() {
    struct Case {
        name: &'static str,
        reflection: bool,
        path: &'static str,
        message: &'static [u8],
        grpc_status: &'static str,
        /// Bytes that the response body contains.
        reply: &'static [u8],
    }
    let cases = [
        Case {
            name: "health check, whole server",
            reflection: false,
            path: "/grpc.health.v1.Health/Check",
            message: b"",
            grpc_status: "0",
            reply: b"\x00\x00\x00\x00\x02\x08\x01",
        },
        Case {
            name: "health check, configured service",
            reflection: false,
            path: "/grpc.health.v1.Health/Check",
            message: b"\x0a\x1arapira.test.v1.EchoService",
            grpc_status: "0",
            reply: b"\x00\x00\x00\x00\x02\x08\x01",
        },
        Case {
            name: "reflection off",
            reflection: false,
            path: REFLECTION,
            message: b"\x3a\x00",
            grpc_status: "12",
            reply: b"",
        },
        Case {
            name: "reflection on",
            reflection: true,
            path: REFLECTION,
            message: b"\x3a\x00",
            grpc_status: "0",
            reply: b"rapira.test.v1.EchoService",
        },
    ];

    let plain = Spawn::grpc(wire_worker()).json_log().spawn();
    let reflecting = Spawn::grpc(wire_worker())
        .grpc_extra("reflection = true")
        .json_log()
        .spawn();
    for case in cases {
        let srv = if case.reflection { &reflecting } else { &plain };
        let mut conn = Conn::open(&listen(srv), Wire::H2).await.expect("connect");
        let got = conn
            .grpc(case.path, &[], &envelope(case.message))
            .await
            .unwrap_or_else(|e| panic!("{}: {e:#}", case.name));
        assert_eq!(
            got.grpc_status(),
            Some(case.grpc_status),
            "{}: {got:?}",
            case.name
        );
        assert!(
            case.reply.is_empty() || got.body.windows(case.reply.len()).any(|w| w == case.reply),
            "{}: {got:?}",
            case.name
        );
    }
    assert!(
        calls(&plain).is_empty() && calls(&reflecting).is_empty(),
        "the plugin answers without PHP"
    );
    stop(plain).await;
    stop(reflecting).await;
}

/// A stop with SIGQUIT ends the plugin with no error, and the worker drops every intake clone.
#[tokio::test]
async fn shutdown_joins_the_server_and_drops_every_intake_clone() {
    let srv = Spawn::grpc(wire_worker()).json_log().spawn();
    let srv = stop(srv).await;
    assert_eq!(plugin_error(&srv), None);

    // The last intake clone goes with the worker's sink, and receive() then throws ClosedException.
    assert!(
        !server_log::app_contexts(&srv.log_file(), "closed").is_empty(),
        "every intake clone is gone"
    );
}

/// A reflection client sends ListServices and leaves the stream open for another request.
async fn reflection_stream(srv: &crate::harness::Server) -> anyhow::Result<hyper::body::Incoming> {
    let ListenAddr::Tcp(addr) = listen(srv) else {
        panic!("expected a TCP listener");
    };
    let first = envelope(b"\x3a\x00");
    let response = open_request(
        addr,
        REFLECTION,
        Some(TimeoutHeader {
            name: "grpc-timeout",
            value: "60S",
        }),
        Some(first.into()),
    )
    .await?;
    let mut body = response.into_body();
    let data = body
        .frame()
        .await
        .expect("reflection reply")?
        .into_data()
        .unwrap();
    let service = tests::grpc::ECHO_SERVICE.as_bytes();
    assert!(data.windows(service.len()).any(|bytes| bytes == service));
    Ok(body)
}

#[tokio::test]
async fn built_in_streams_end_at_the_deadline_after_the_first_reply() -> anyhow::Result<()> {
    let srv = Spawn::grpc(wire_worker())
        .grpc_extra("reflection = true\ndefault_timeout_secs = 1\nmax_timeout_secs = 1")
        .spawn();
    let mut conn = Conn::open(&listen(&srv), Wire::Http1).await?;
    let watch = tokio::time::timeout(
        Duration::from_secs(5),
        conn.send(
            Method::POST,
            "/grpc.health.v1.Health/Watch",
            &[("content-type", "application/connect+proto")],
            &envelope(b""),
        ),
    )
    .await??;
    drop(conn);
    let frames = tests::grpc::envelopes(&watch.body);
    let [first, end] = &frames[..] else {
        panic!("{watch:?}")
    };
    assert_eq!(
        (first.flags, &first.message[..]),
        (0, &b"\x08\x01"[..]),
        "SERVING"
    );
    assert_eq!(end.flags, 2);
    let end: Value = serde_json::from_slice(&end.message)?;
    assert_eq!(end["error"]["code"], "deadline_exceeded");

    let response = tokio::time::timeout(Duration::from_secs(5), async {
        reflection_stream(&srv)
            .await?
            .collect()
            .await
            .map_err(anyhow::Error::from)
    })
    .await??;
    assert_eq!(
        response.trailers().expect("reflection trailers")["grpc-status"],
        "4"
    );
    stop(srv).await;
    Ok(())
}

#[tokio::test]
async fn drain_reports_an_open_reflection_call() -> anyhow::Result<()> {
    let srv = Spawn::grpc(wire_worker())
        .grpc_extra("reflection = true")
        .toml("[server]\nstop_timeout_secs = 1")
        .json_log()
        .spawn();
    let body = tokio::time::timeout(Duration::from_secs(5), reflection_stream(&srv)).await??;
    signal(srv.pid(), libc::SIGQUIT);
    let srv = exited(srv).await;
    let error = plugin_error(&srv).expect("the drain cut the reflection call");
    assert!(error.contains("grpc drain timed out"), "{error}");
    drop(body);
    Ok(())
}

/// The drain grace is `[server] stop_timeout_secs` less the smaller of 5 s and half of it: 4 s gives 2 s, and 1 s gives 500 ms.
#[tokio::test]
async fn drain_waits_for_calls_within_the_grace() {
    struct Case {
        name: &'static str,
        /// PHP answers the call this long after the stop. With None, PHP holds the call past the grace.
        answer_after: Option<Duration>,
        stop_timeout_secs: u64,
        grpc_status: Option<&'static str>,
        /// A text of the plugin error. None when the plugin stops clean.
        shutdown: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "a call that ends inside the grace completes",
            answer_after: Some(Duration::from_millis(100)),
            stop_timeout_secs: 4,
            grpc_status: Some("0"),
            shutdown: None,
        },
        Case {
            name: "a call past the grace is cut",
            answer_after: None,
            stop_timeout_secs: 1,
            grpc_status: None,
            shutdown: Some("grpc drain timed out"),
        },
    ];
    for case in cases {
        let srv = Spawn::grpc(fixture("grpc/unary-worker.php"))
            .toml(&format!(
                "[server]\nstop_timeout_secs = {}",
                case.stop_timeout_secs
            ))
            .json_log()
            .spawn();
        let marker = srv.dir.join("marker");
        // PHP answers a "hold:" call once the marker exists, and holds a "cancel" call until the plugin drops it.
        let (message, reached) = match case.answer_after {
            Some(_) => (format!("hold:{}", marker.display()), "held"),
            None => ("cancel".to_owned(), "got"),
        };
        let mut conn = Conn::open(&listen(&srv), Wire::H2).await.expect("connect");
        let client = tokio::spawn(async move {
            conn.grpc(ECHO_PATH, &[], &envelope(message.as_bytes()))
                .await
        });
        let log = srv.log_file();
        tokio::task::spawn_blocking(move || server_log::wait_app_record(&log, reached))
            .await
            .expect("the call reached PHP");

        signal(srv.pid(), libc::SIGQUIT);
        if let Some(delay) = case.answer_after {
            tokio::time::sleep(delay).await;
            std::fs::write(&marker, b"go").unwrap();
        }
        let srv = exited(srv).await;
        let got = client.await.unwrap();
        assert_eq!(
            got.as_ref().ok().and_then(|r| r.grpc_status()),
            case.grpc_status,
            "{}: {got:?}",
            case.name
        );
        let error = plugin_error(&srv);
        match case.shutdown {
            None => assert_eq!(error, None, "{}", case.name),
            Some(text) => assert!(
                error.as_ref().is_some_and(|e| e.contains(text)),
                "{}: {error:?}",
                case.name
            ),
        }
    }
}

/// Both an open Watch and a final Watch report NOT_SERVING and end within the grace period.
#[tokio::test]
async fn drain_ends_health_watch_streams() {
    // A stop timeout of 4 s gives a drain grace of 2 s.
    let grace = Duration::from_secs(2);
    let srv = Spawn::grpc(wire_worker())
        .toml("[server]\nstop_timeout_secs = 4")
        .json_log()
        .spawn();
    let mut last = Conn::open(&listen(&srv), Wire::Http1)
        .await
        .expect("connect");
    let mut conn = Conn::open(&listen(&srv), Wire::H2).await.expect("connect");
    let watch = conn
        .request(
            Method::POST,
            "/grpc.health.v1.Health/Watch",
            &[("content-type", "application/grpc"), ("te", "trailers")],
            &envelope(b""),
        )
        .await
        .unwrap();
    let mut body = watch.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&first[..], b"\x00\x00\x00\x00\x02\x08\x01", "SERVING first");

    let started = Instant::now();
    signal(srv.pid(), libc::SIGQUIT);
    assert!(wait_log_contains(&srv, "draining open connections", grace));
    let last = last.send(
        Method::POST,
        "/grpc.health.v1.Health/Watch",
        &[("content-type", "application/connect+proto")],
        b"\0\0\0\0\0",
    );
    let (srv, rest, last) = tokio::join!(exited(srv), body.collect(), last);
    assert_eq!(plugin_error(&srv), None);
    assert!(
        started.elapsed() < grace / 2,
        "took {:?}",
        started.elapsed()
    );
    let rest = rest.unwrap();
    let trailers = rest.trailers().cloned().unwrap_or_default();
    assert_eq!(
        trailers.get("grpc-status").map(|v| v.as_bytes()),
        Some(&b"0"[..]),
        "{trailers:?}"
    );
    assert_eq!(&rest.to_bytes()[..], b"\0\0\0\0\x02\x08\x02", "NOT_SERVING");
    let last = last.expect("the final Watch ends");
    assert_eq!(last.status, 200);
    assert_eq!(last.field("connection"), Some("close"));
    let frames = tests::grpc::envelopes(&last.body);
    let [status, end] = &frames[..] else {
        panic!("{frames:?}")
    };
    assert_eq!((status.flags, &status.message[..]), (0, &b"\x08\x02"[..]));
    assert_eq!(end.flags, 2);
    let end: Value = serde_json::from_slice(&end.message).unwrap();
    assert!(end.is_object() && end.get("error").is_none(), "{end}");
}

enum Next {
    Frame { kind: u8, flags: u8 },
    Closed,
}

/// Reads one HTTP/2 frame. A read past the socket read timeout fails the test. https://www.rfc-editor.org/rfc/rfc9113#section-4.1
fn next_frame(stream: &mut TcpStream) -> Next {
    let mut head = [0u8; 9];
    if let Err(e) = stream.read_exact(&mut head) {
        return match e.kind() {
            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => Next::Closed,
            _ => panic!("no frame within the read timeout: {e}"),
        };
    }
    let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).expect("the frame payload");
    Next::Frame {
        kind: head[3],
        flags: head[4],
    }
}

fn idle_h2(srv: &crate::harness::Server) -> TcpStream {
    let mut stream = TcpStream::connect(srv.addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .expect("read timeout");
    // The client connection preface, then an empty SETTINGS frame. https://www.rfc-editor.org/rfc/rfc9113#section-3.4
    stream
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")
        .expect("write the preface");
    loop {
        match next_frame(&mut stream) {
            Next::Frame {
                kind: 0x4,
                flags: 0,
            } => stream
                .write_all(b"\0\0\0\x04\x01\0\0\0\0")
                .expect("acknowledge the server SETTINGS"),
            Next::Frame {
                kind: 0x4,
                flags: 1,
            } => return stream,
            Next::Frame { .. } => {}
            Next::Closed => panic!("the listener closed the connection before the SETTINGS ACK"),
        }
    }
}

#[test]
fn drain_sends_goaway_to_an_idle_h2_connection_without_a_request() {
    let srv = Spawn::grpc(wire_worker()).spawn();
    let mut stream = idle_h2(&srv);
    signal(srv.pid(), libc::SIGQUIT);
    loop {
        match next_frame(&mut stream) {
            Next::Frame { kind: 0x7, .. } => break,
            Next::Frame { .. } => {}
            Next::Closed => panic!("the listener closed the connection before GOAWAY"),
        }
    }
}

/// A silent peer gets a PING after `keepalive_interval_secs` without a read, and the listener closes the connection when the PING has no ACK within `keepalive_timeout_secs`. With 1 s each, both events come within the 4 s read timeout; the 10 s defaults miss it. https://www.rfc-editor.org/rfc/rfc9113#section-6.7
#[test]
fn keepalive_pings_a_silent_peer_and_closes_it() {
    let srv = Spawn::grpc(wire_worker())
        .grpc_extra("keepalive_interval_secs = 1\nkeepalive_timeout_secs = 1")
        .spawn();
    let mut stream = idle_h2(&srv);
    loop {
        match next_frame(&mut stream) {
            Next::Frame {
                kind: 0x6,
                flags: 0,
            } => break,
            Next::Frame { .. } => {}
            Next::Closed => panic!("the listener closed the connection before a PING"),
        }
    }
    // Only a GOAWAY may come before the close.
    while let Next::Frame { kind, .. } = next_frame(&mut stream) {
        assert_eq!(
            kind, 0x7,
            "a frame other than GOAWAY after the unanswered PING"
        );
    }
}
