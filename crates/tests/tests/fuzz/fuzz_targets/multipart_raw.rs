//! Compare a whole multipart body with a batch of frames and single bytes.
//! The first line holds the Content-Type value. The body starts after the LF.

#![no_main]

use std::sync::LazyLock;

use http::StatusCode;
use rapira_fuzz::{HeaderValues, header_values};
use rapira_http::multipart::{Limits, Parser, Uploads, boundary, is_multipart};

/// Small limits, so that a 4 KiB input can go over each count and size limit.
static LIMITS: LazyLock<Limits> = LazyLock::new(|| Limits {
    dir: rapira_fuzz::spool_dir(),
    max_file_size: 1024,
    max_field_size: 1024,
    max_files: 4,
    max_parts: 8,
    max_part_headers: 4,
});

/// A malformed body gives 400 and a body over a limit gives 413. An I/O error gives 500, which the allowed list refuses.
fn rejected(status: StatusCode, allowed: &[u16]) {
    assert!(allowed.contains(&status.as_u16()), "status {status}");
}

/// Asserts one entry per name, with names compared byte for byte, a value in each entry, and at most max_part_headers field lines in all.
fn assert_grouped(headers: &[HeaderValues], l: &Limits) {
    let mut lines = 0;
    for (i, h) in headers.iter().enumerate() {
        assert!(!h.values.is_empty(), "entry without a value: {}", h.name);
        assert!(
            headers[..i].iter().all(|o| o.name != h.name),
            "repeated entry: {}",
            h.name
        );
        lines += h.values.len();
    }
    assert!(lines <= l.max_part_headers, "{lines} field lines");
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let (content_type, body) = data.split_once(|&b| b == b'\n').unwrap_or((data, &[]));
    if !is_multipart(content_type) {
        return;
    }
    let b = match boundary(content_type) {
        Ok(b) => b,
        Err(e) => return rejected(e, &[400]),
    };
    // A boundary has 1 or more characters, as in php-src.
    assert!(!b.is_empty(), "empty boundary");
    for suffix in [
        b"; (copy) BOUNDARY=x".as_slice(),
        b", Boundary=x".as_slice(),
    ] {
        let invalid = [content_type, suffix].concat();
        assert_eq!(
            boundary(&invalid),
            Err(StatusCode::BAD_REQUEST),
            "invalid boundary accepted: {}",
            invalid.escape_ascii()
        );
    }
    if body.is_empty() {
        return;
    }
    let l = &*LIMITS;
    let whole = rapira_fuzz::parse(&[body], &b, l);
    let parts = rapira_fuzz::split(body);
    let uploads = Uploads::prepare(l.clone()).expect("claim spool directory");
    // Assert fail-fast 413 on an unclosed oversized field during feed() before finish().
    let mut oversized_field = Vec::with_capacity(b.len() + 48 + l.max_field_size + 1);
    oversized_field.extend_from_slice(b"--");
    oversized_field.extend_from_slice(&b);
    oversized_field.extend_from_slice(b"\r\ncontent-disposition: form-data; name=x\r\n\r\n");
    oversized_field.resize(oversized_field.len() + l.max_field_size + 1, b'a');
    let mut fast_field = Parser::new(&b, uploads.clone(), None);
    assert_eq!(
        fast_field.feed(&oversized_field),
        Err(StatusCode::PAYLOAD_TOO_LARGE),
        "oversized field must fail fast during feed()"
    );
    // Assert fail-fast 400 on a bare delimiter directly after part headers during feed().
    let mut bare = Vec::with_capacity(b.len() * 2 + 52);
    bare.extend_from_slice(b"--");
    bare.extend_from_slice(&b);
    bare.extend_from_slice(b"\r\ncontent-disposition: form-data; name=x\r\n\r\n--");
    bare.extend_from_slice(&b);
    bare.extend_from_slice(b"--\r\n");
    let mut bare_parser = Parser::new(&b, uploads.clone(), None);
    assert_eq!(
        bare_parser.feed(&bare),
        Err(StatusCode::BAD_REQUEST),
        "bare delimiter must reject with 400 during feed()"
    );
    // Assert fail-fast 413 on an unclosed oversized file during feed() periodically to limit disk I/O.
    if body.len() & 7 == 0 {
        let mut oversized_file = Vec::with_capacity(b.len() + 64 + l.max_file_size as usize + 1);
        oversized_file.extend_from_slice(b"--");
        oversized_file.extend_from_slice(&b);
        oversized_file.extend_from_slice(
            b"\r\ncontent-disposition: form-data; name=f; filename=a.bin\r\n\r\n",
        );
        oversized_file.resize(oversized_file.len() + l.max_file_size as usize + 1, b'b');
        let mut fast_file = Parser::new(&b, uploads.clone(), None);
        assert_eq!(
            fast_file.feed(&oversized_file),
            Err(StatusCode::PAYLOAD_TOO_LARGE),
            "oversized file must fail fast during feed()"
        );
    }
    let mut batch = Parser::new(&b, uploads.clone(), None);
    let (first, rest) = parts.split_first().unwrap();
    let frames = rest.iter().cloned().map(Ok).collect();
    let parsed = batch
        .feed_batch(first, frames)
        .and_then(|()| batch.finish());
    rapira_fuzz::assert_same_parse("batch of frames", &whole, &parsed);
    drop(parsed);
    // A later transport error must not replace an earlier parser error.
    let mut direct = Parser::new(&b, uploads.clone(), None);
    let mut batch = Parser::new(&b, uploads, None);
    let error = if body.len().is_multiple_of(2) {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    };
    let mut frames: Vec<_> = rest.iter().take(6).cloned().map(Ok).collect();
    frames.push(Err(error));
    let expected = parts
        .iter()
        .take(7)
        .try_for_each(|part| direct.feed(part))
        .and(Err(error));
    assert_eq!(batch.feed_batch(first, frames), expected);
    let single: Vec<&[u8]> = body.chunks(1).collect();
    rapira_fuzz::assert_same_parse("single bytes", &whole, &rapira_fuzz::parse(&single, &b, l));
    let form = match whole {
        Ok(form) => form,
        Err(e) => return rejected(e, &[400, 413]),
    };
    assert!(form.fields.len() + form.files.len() <= l.max_parts);
    assert!(form.files.len() <= l.max_files);
    for f in &form.fields {
        assert!(!form.field_name(f).is_empty());
        assert!(form.field_value(f).len() <= l.max_field_size);
        let headers: Vec<HeaderValues> = form.field_headers(f).map(header_values).collect();
        assert_grouped(&headers, l);
    }
    for f in &form.files {
        assert!(!form.file_name(f).is_empty());
        assert!(f.size <= l.max_file_size);
        let headers: Vec<HeaderValues> = form.file_headers(f).map(header_values).collect();
        assert_grouped(&headers, l);
    }
});
