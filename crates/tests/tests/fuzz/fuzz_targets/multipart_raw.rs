//! Passes raw bytes through the multipart parser of the dispatcher mode. The bytes before the first LF are the Content-Type value and the rest is the body. The calls follow `read_request_body` in `crates/plugins/http/src/intake/mod.rs`. The target parses the body once as one part, once split into parts and once byte by byte, and the results must agree.

#![no_main]

use std::sync::LazyLock;

use http::StatusCode;
use rapira_fuzz::{HeaderValues, header_values};
use rapira_http::multipart::{Limits, boundary, is_multipart};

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
    let (content_type, body) = match data.iter().position(|&b| b == b'\n') {
        Some(i) => (&data[..i], &data[i + 1..]),
        None => (data, &[][..]),
    };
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
    let lens: Vec<usize> = parts.iter().map(|p| p.len()).collect();
    rapira_fuzz::assert_same_parse(
        format_args!("parts {lens:?}"),
        &whole,
        &rapira_fuzz::parse(&parts, &b, l),
    );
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
