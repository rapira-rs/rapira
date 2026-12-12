//! First line: the response type. Second line: the path. Other lines: one field per line.
#![no_main]

use http::{HeaderValue, Method, Version, header};
use httpdate::HttpDate;
use rapira_compress::{Compress, Settings};
use rapira_http_middleware::{Middleware, Peer, PeerAddr, RequestCtx, ResponseHead};
use rapira_static_files::{Selection, StaticFiles, select};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let mut lines = data.splitn(3, |&b| b == b'\n');
    let shape = lines.next().unwrap();
    let path = lines.next().unwrap_or_default();
    let headers = rapira_fuzz::header_map(lines.next().unwrap_or_default());

    let files = StaticFiles::new("/public".into(), vec![".php".into()]);
    if let Ok(path) = std::str::from_utf8(path)
        && let Some(file) = files.file_path(path)
    {
        let rel = file
            .strip_prefix(Path::new("/public"))
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!rel.split('/').any(|p| p.starts_with('.')));
        assert!(!rel.to_ascii_lowercase().ends_with(".php"));
    }

    let tag = HeaderValue::from_static("\"asset\"");
    let size = if shape == b"empty" { 0 } else { 4096 };
    let modified = (shape != b"nodate")
        .then(|| HttpDate::from(UNIX_EPOCH + Duration::from_secs(1_700_000_000)));
    let get = select(&Method::GET, &headers, Some(&tag), modified, size);
    let head = select(&Method::HEAD, &headers, Some(&tag), modified, size);
    match get {
        Selection::PreconditionFailed => assert!(matches!(head, Selection::PreconditionFailed)),
        Selection::NotModified => assert!(matches!(head, Selection::NotModified)),
        _ => assert!(matches!(head, Selection::Full)),
    }
    if let Selection::Partial(range) = &get {
        assert!(headers.contains_key(header::RANGE));
        assert!(range.start < range.end && range.end <= size);
        assert!(headers.get(header::IF_RANGE).is_none_or(|v| v == tag));
    }
    if headers.contains_key(header::IF_RANGE) {
        let untagged = select(&Method::GET, &headers, None, modified, size);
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
        && size > 0
        && headers.get(header::IF_RANGE).is_none_or(|v| v == tag)
        && headers
            .get(header::RANGE)
            .is_some_and(|v| v == "bytes=-99999")
    {
        assert!(matches!(get, Selection::Partial(ref r) if *r == (0..size)));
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

    let mut req = RequestCtx {
        method: Method::GET,
        uri: "/".parse().unwrap(),
        version: Version::HTTP_11,
        peer: Peer {
            remote: PeerAddr::Unix(None),
            server: PeerAddr::Unix(None),
            https: false,
            received_at: 0.0,
        },
        headers,
        extensions: Default::default(),
    };
    let compress = Compress::new(Settings::default());
    compress.on_request(&mut req);
    let mut get = ResponseHead::new(200);
    get.headers
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    for field in ["content-digest", "repr-digest"] {
        if let Some(value) = req.headers.get(field) {
            get.headers.insert(field, value.clone());
        }
    }
    get.no_transform = shape == b"slice";
    let len = if shape == b"tiny" { 4 } else { size };
    let mut head = get.clone();
    head.omitted_len = (shape != b"unknown").then_some(len);
    get.known_len = Some(len);
    let encoded = compress
        .on_response_head(false, &req.extensions, &mut get)
        .is_some();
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
    if shape == b"slice"
        || len < 1024
        || req.headers.contains_key("content-digest")
        || req.headers.contains_key("repr-digest")
    {
        assert!(!encoded);
    } else if req.headers.get_all(header::ACCEPT_ENCODING).iter().count() == 1
        && req
            .headers
            .get(header::ACCEPT_ENCODING)
            .is_some_and(|v| v == "gzip" || v == "zstd")
    {
        assert!(encoded);
    }
});
