//! First line: the response type. Second line: the path. Other lines: one field per line.
#![no_main]

use http::{HeaderValue, Method, Version, header};
use httpdate::HttpDate;
use rapira_http::middleware::compress::{Compress, Settings};
use rapira_http::middleware::static_files::{Selection, StaticFiles, select};
use rapira_http::middleware::{
    BodyEncoder, FlushMode, Middleware, Peer, PeerAddr, RepresentationMeta, RequestCtx,
    ResponseHead,
};
use std::io::Read as _;
use std::sync::LazyLock;
use std::time::{Duration, UNIX_EPOCH};

/// Shared instance exercises ZstdPool context reuse and reinit across fuzz iterations.
static COMPRESS: LazyLock<Compress> = LazyLock::new(|| Compress::new(Settings::default()));

fn verify_round_trip(mut encoder: Box<dyn BodyEncoder>, encoding: &[u8], payload: &[u8]) {
    let split1 = payload.len() / 3;
    let split2 = (payload.len() * 2) / 3;
    let mut wire = Vec::new();
    encoder
        .encode(&payload[..split1], FlushMode::None, &mut wire)
        .expect("encode None chunk");
    let before_sync = wire.len();
    encoder
        .encode(&payload[split1..split2], FlushMode::Sync, &mut wire)
        .expect("encode Sync chunk");
    if split2 > 0 {
        assert!(
            wire.len() > before_sync,
            "FlushMode::Sync must emit buffered bytes"
        );
    }
    encoder
        .encode(&payload[split2..], FlushMode::Finish, &mut wire)
        .expect("encode Finish chunk");

    let decoded = match encoding {
        b"gzip" => {
            let mut dec = flate2::read::GzDecoder::new(wire.as_slice());
            let mut out = Vec::new();
            dec.read_to_end(&mut out).expect("valid gzip stream");
            out
        }
        b"zstd" => zstd::stream::decode_all(wire.as_slice()).expect("valid zstd stream"),
        other => panic!("unexpected Content-Encoding {other:?}"),
    };
    assert_eq!(decoded, payload, "decompressed bytes must match input");
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let mut lines = data.splitn(3, |&b| b == b'\n');
    let shape = lines.next().unwrap();
    let path = lines.next().unwrap_or_default();
    let headers = rapira_fuzz::header_map(lines.next().unwrap_or_default());

    let files = StaticFiles::new("/public".into(), vec![".php".into()]);
    if let Ok(path) = std::str::from_utf8(path)
        && let Some(rel) = files.relative_path(path)
    {
        assert!(!rel.starts_with('/'));
        assert!(!rel.split('/').any(|p| p.starts_with('.')));
        assert!(!rel.to_ascii_lowercase().ends_with(".php"));
    }

    let mut req = RequestCtx {
        method: Method::GET,
        uri: "/".parse().unwrap(),
        version: Version::HTTP_11,
        peer: Peer {
            remote: PeerAddr::Unix(None),
            server: PeerAddr::Unix(None),
            https: false,
            tls: None,
            received_at: 0.0,
        },
        headers,
        extensions: Default::default(),
    };
    let compress = &*COMPRESS;
    compress.on_request(&mut req);
    let headers = &req.headers;
    let tag = HeaderValue::from_static("\"asset\"");
    let size = match shape {
        b"empty" => 0,
        b"tiny" => 4,
        _ => 4096,
    };
    let full = RepresentationMeta {
        content_type: HeaderValue::from_static("text/plain"),
        len: size,
    };
    let modified = (shape != b"nodate")
        .then(|| HttpDate::from(UNIX_EPOCH + Duration::from_secs(1_700_000_000)));
    let negotiated = req.extensions.get();
    let get = select(
        &Method::GET,
        headers,
        Some(&tag),
        modified,
        &full,
        negotiated,
    );
    let head = select(
        &Method::HEAD,
        headers,
        Some(&tag),
        modified,
        &full,
        negotiated,
    );
    let coded = negotiated.is_some() && size >= 1024;
    if headers.get_all(header::IF_MATCH).iter().count() == 1
        && headers.get(header::IF_MATCH) == Some(&tag)
    {
        assert_eq!(matches!(get, Selection::PreconditionFailed), coded);
    }
    match get {
        Selection::PreconditionFailed => assert!(matches!(head, Selection::PreconditionFailed)),
        Selection::NotModified => {
            assert!(matches!(head, Selection::NotModified));
            let mut not_modified = ResponseHead::new(304);
            not_modified.headers.insert(header::ETAG, tag.clone());
            let mut ext = req.extensions.clone();
            ext.insert(full.clone());
            assert!(
                compress
                    .on_response_head(false, &ext, &mut not_modified)
                    .is_none()
            );
            assert!(!not_modified.headers.contains_key(header::CONTENT_ENCODING));
            assert_eq!(
                not_modified.headers.contains_key(header::VARY),
                size >= 1024
            );
            let want_tag = if coded {
                HeaderValue::from_static("W/\"asset\"")
            } else {
                tag.clone()
            };
            assert_eq!(not_modified.headers.get(header::ETAG), Some(&want_tag));
        }
        _ => assert!(matches!(head, Selection::Full)),
    }
    if let Selection::Partial(range) = &get {
        assert!(headers.contains_key(header::RANGE));
        assert!(range.start < range.end && range.end <= size);
        let mut partial = ResponseHead::new(206);
        partial.known_len = Some(range.end - range.start);
        partial.headers.insert(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", range.start, range.end - 1, size)
                .parse()
                .unwrap(),
        );
        partial.headers.insert(header::ETAG, tag.clone());
        partial
            .headers
            .insert(header::CONTENT_TYPE, full.content_type.clone());
        let mut ext = req.extensions.clone();
        ext.insert(full.clone());
        assert!(
            compress
                .on_response_head(false, &ext, &mut partial)
                .is_none()
        );
        assert_eq!(partial.headers.get(header::ETAG), Some(&tag));
        assert!(!partial.headers.contains_key(header::CONTENT_ENCODING));
        assert_eq!(partial.headers.contains_key(header::VARY), size >= 1024);
    }
    let mut if_range = headers.get_all(header::IF_RANGE).iter();
    let can_resume = match (if_range.next(), if_range.next()) {
        (None, _) => true,
        (Some(v), None) => !coded && v == tag,
        (Some(_), Some(_)) => false,
    };
    if !can_resume {
        assert!(!matches!(
            get,
            Selection::Partial(_) | Selection::Unsatisfiable
        ));
    }
    if headers.contains_key(header::IF_RANGE) {
        let untagged = select(&Method::GET, headers, None, modified, &full, negotiated);
        assert!(!matches!(
            untagged,
            Selection::Partial(_) | Selection::Unsatisfiable
        ));
    }
    if !headers.contains_key(header::IF_MATCH)
        && !headers.contains_key(header::IF_UNMODIFIED_SINCE)
        && headers
            .get(header::IF_NONE_MATCH)
            .is_some_and(|v| v == "W/\"asset\"" || v == tag)
    {
        assert!(matches!(get, Selection::NotModified));
    }
    if !matches!(get, Selection::PreconditionFailed | Selection::NotModified)
        && let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && range
            .split_once('=')
            .is_none_or(|(unit, _)| !unit.eq_ignore_ascii_case("bytes"))
    {
        assert!(matches!(get, Selection::Full));
    }
    if !matches!(get, Selection::PreconditionFailed | Selection::NotModified)
        && can_resume
        && headers.get_all(header::RANGE).iter().count() == 1
        && let Some(spec) = headers.get(header::RANGE)
        && let Ok(spec_str) = spec.to_str()
        && let Some((unit, rest)) = spec_str.split_once('=')
        && unit.eq_ignore_ascii_case("bytes")
    {
        let items = rest
            .split(',')
            .map(|s| s.trim_matches([' ', '\t']))
            .filter(|s| !s.is_empty())
            .count();
        if size == 0 {
            assert!(matches!(get, Selection::Unsatisfiable));
        } else {
            match &get {
                Selection::Partial(_) => assert_eq!(items, 1),
                Selection::Full => assert!(items >= 2),
                Selection::Unsatisfiable => {}
                _ => unreachable!(),
            }
            match spec.as_bytes() {
                b"bytes=-99999" | b"bytes=-00099999" => {
                    assert!(matches!(&get, Selection::Partial(r) if *r == (0..size)))
                }
                b"bytes=0001-0002" | b"bytes=, 1-2,," => {
                    assert!(matches!(&get, Selection::Partial(r) if *r == (1..3)))
                }
                b"bytes=1-3" => {
                    assert!(matches!(&get, Selection::Partial(r) if *r == (1..4)))
                }
                b"bytes=0002-18446744073709551616" => {
                    assert!(matches!(&get, Selection::Partial(r) if *r == (2..size)))
                }
                b"bytes=0-1,-0" | b"bytes=0-1,4-6" => assert!(matches!(get, Selection::Full)),
                b"bytes=+1-3"
                | b"bytes=-0000"
                | b"bytes=0-1,5-2"
                | b"bytes=0-1,18446744073709551616-18446744073709551615"
                | b"bytes=10000-20000,30000-40000" => {
                    assert!(matches!(get, Selection::Unsatisfiable))
                }
                _ => {}
            }
        }
    }
    // Without a modification time, neither date condition can select a status.
    if modified.is_none()
        && !headers.contains_key(header::IF_MATCH)
        && !headers.contains_key(header::IF_NONE_MATCH)
    {
        assert!(matches!(head, Selection::Full));
    }
    if modified.is_some()
        && !headers.contains_key(header::IF_MATCH)
        && !headers.contains_key(header::IF_UNMODIFIED_SINCE)
        && !headers.contains_key(header::IF_NONE_MATCH)
        && headers.get_all(header::IF_MODIFIED_SINCE).iter().count() == 1
        && headers
            .get(header::IF_MODIFIED_SINCE)
            .is_some_and(|v| v == "Tue, 14 Nov 2023 22:13:20 GMT")
    {
        assert!(matches!(get, Selection::NotModified));
    }

    let mut get = ResponseHead::new(200);
    get.headers.insert(header::CONTENT_TYPE, full.content_type);
    for field in ["content-digest", "repr-digest"] {
        if let Some(value) = req.headers.get(field) {
            get.headers.insert(field, value.clone());
        }
    }
    get.no_transform = shape == b"slice";
    let mut head = get.clone();
    head.omitted_len = (shape != b"unknown").then_some(size);
    get.known_len = Some(size);
    let encoder = compress.on_response_head(false, &req.extensions, &mut get);
    let encoded = encoder.is_some();
    assert!(
        compress
            .on_response_head(true, &req.extensions, &mut head)
            .is_none()
    );
    if shape == b"unknown" {
        assert!(!head.headers.contains_key(header::CONTENT_ENCODING));
    } else {
        assert_eq!(get.headers, head.headers);
    }
    assert_eq!(encoded, get.headers.contains_key(header::CONTENT_ENCODING));
    if let Some(encoder) = encoder {
        let encoding = get
            .headers
            .get(header::CONTENT_ENCODING)
            .expect("encoded response sets Content-Encoding")
            .as_bytes();
        verify_round_trip(encoder, encoding, data);
        // Exercise dropping an unfinished encoder and reusing its pooled zstd context.
        if data.first().is_some_and(|b| b & 0x0f == 0) {
            let mut aborted_head = ResponseHead::new(200);
            aborted_head
                .headers
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
            aborted_head.known_len = Some(size);
            if let Some(mut aborted) =
                compress.on_response_head(false, &req.extensions, &mut aborted_head)
            {
                let mut scratch = Vec::new();
                aborted
                    .encode(&data[..data.len() / 2], FlushMode::None, &mut scratch)
                    .expect("encode aborted prefix");
            }
            let mut reused_head = ResponseHead::new(200);
            reused_head
                .headers
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
            reused_head.known_len = Some(size);
            let reused = compress
                .on_response_head(false, &req.extensions, &mut reused_head)
                .expect("reused encoder");
            let reused_encoding = reused_head
                .headers
                .get(header::CONTENT_ENCODING)
                .expect("reused Content-Encoding")
                .as_bytes();
            verify_round_trip(reused, reused_encoding, data);
        }
    }
    if shape == b"slice"
        || size < 1024
        || req.headers.contains_key("content-digest")
        || req.headers.contains_key("repr-digest")
    {
        assert!(!encoded);
    } else {
        let mut accept = req.headers.get_all(header::ACCEPT_ENCODING).iter();
        if let (Some(accept), None) = (accept.next(), accept.next()) {
            match accept.as_bytes() {
                b"gzip" | b"zstd" => assert!(encoded),
                b"gzip;q=0" | b"zstd;q=0" => assert!(!encoded),
                b"zstd;q=0.5, gzip;q=0.9" => {
                    assert_eq!(
                        get.headers.get(header::CONTENT_ENCODING),
                        Some(&HeaderValue::from_static("gzip"))
                    );
                }
                _ => {}
            }
        }
    }
});
