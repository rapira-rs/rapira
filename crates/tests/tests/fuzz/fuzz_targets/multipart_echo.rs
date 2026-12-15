//! Encodes generated parts the way a browser does, parses the body, and compares the result with the parts byte for byte. The target parses the body once as one part, once split into parts and once byte by byte, and the results must agree.

#![no_main]

use std::sync::LazyLock;

use arbitrary::{Arbitrary, Unstructured};
use http::StatusCode;
use rapira_fuzz::{HeaderValues, MAX_LEN, header_values};
use rapira_http::multipart::{Limits, boundary, is_multipart};

#[derive(Arbitrary)]
enum MediaKind<'a> {
    None,
    Empty,
    Plain(&'a [u8]),
    Commented(&'a [u8]),
    Multiple { first: &'a [u8], second: &'a [u8] },
}

#[derive(Arbitrary)]
struct EchoPart<'a> {
    name: &'a [u8],
    filename: Option<&'a [u8]>,
    content_type: MediaKind<'a>,
    headers: Vec<(&'a [u8], &'a [u8])>,
    data: &'a [u8],
}

#[derive(Arbitrary)]
struct EchoForm<'a> {
    boundary: &'a [u8],
    parts: Vec<EchoPart<'a>>,
}

/// A name or filename: the bytes between the quotes on the wire, and the value that the parser must return.
struct Quoted {
    wire: Vec<u8>,
    value: Vec<u8>,
}

/// One generated part as the client encodes it.
struct Sent<'a> {
    name: Vec<u8>,
    filename: Option<Vec<u8>>,
    headers: Vec<(String, Vec<u8>)>,
    data: &'a [u8],
}

const MAX_PARTS: usize = 16;
const MAX_EXTRA_HEADERS: usize = 8;

/// Limits that a generated body never reaches.
static LIMITS: LazyLock<Limits> = LazyLock::new(|| Limits {
    dir: rapira_fuzz::spool_dir(),
    max_file_size: MAX_LEN as u64,
    max_field_size: MAX_LEN,
    max_files: MAX_PARTS,
    max_parts: MAX_PARTS,
    max_part_headers: 32,
});

/// RFC 2046 bchars: https://www.rfc-editor.org/rfc/rfc2046#section-5.1.1
const BCHARS: &[u8] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz'()+_,-./:=? ";

/// A browser writes `"` as %22 and sends `\` raw: https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#multipart/form-data-encoding-algorithm
/// So a value with a `"` stands for a client that escapes `\` and `"`, as Go does: https://github.com/golang/go/blob/go1.27.3/src/mime/multipart/writer.go#L128
fn quoted(raw: &[u8]) -> Quoted {
    let mut value: Vec<u8> = raw
        .iter()
        .copied()
        // The parser rejects a control byte other than HTAB, as RFC 9110 field-value does: https://www.rfc-editor.org/rfc/rfc9110#section-5.5
        .filter(|&b| b == b'\t' || (b >= 0x20 && b != 0x7f))
        .collect();
    if value.contains(&b'"') {
        let wire = value
            .iter()
            .flat_map(|&b| match b {
                b'\\' | b'"' => vec![b'\\', b],
                _ => vec![b],
            })
            .collect();
        return Quoted { wire, value };
    }
    // The parser unescapes \\ and \" as php-src does, and a browser sends '\' raw. They agree when no '\' follows a '\' and no '\' ends the value.
    value.dedup_by(|a, b| *a == b'\\' && *b == b'\\');
    if value.last() == Some(&b'\\') {
        value.pop();
    }
    Quoted {
        wire: value.clone(),
        value,
    }
}

/// RFC 9110 field-value bytes without leading or trailing whitespace: https://www.rfc-editor.org/rfc/rfc9110#section-5.5
fn value_bytes(raw: &[u8]) -> Vec<u8> {
    let v: Vec<u8> = raw
        .iter()
        .copied()
        .filter(|&b| b == b'\t' || (b >= 0x20 && b != 0x7f))
        .collect();
    v.trim_ascii().to_vec()
}

/// RFC 9110 tchar: https://www.rfc-editor.org/rfc/rfc9110#section-5.6.2
fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// The sent field lines as the contract groups them: one entry per name in first-seen order, the values in field line order, names compared byte for byte.
fn grouped(lines: &[(String, Vec<u8>)]) -> Vec<HeaderValues> {
    let mut out = Vec::new();
    for (i, (name, _)) in lines.iter().enumerate() {
        if lines[..i].iter().any(|(n, _)| n == name) {
            continue;
        }
        let mut values = Vec::new();
        for (n, v) in &lines[i..] {
            if n == name {
                values.push(v.clone());
            }
        }
        out.push(HeaderValues {
            name: name.clone(),
            values,
        });
    }
    out
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_LEN {
        return;
    }
    let Ok(form) = EchoForm::arbitrary_take_rest(Unstructured::new(data)) else {
        return;
    };
    let mut bnd: Vec<u8> = form
        .boundary
        .iter()
        .copied()
        .filter(|b| BCHARS.contains(b))
        .take(70)
        .collect();
    // RFC 2046 bcharsnospace: the last boundary character is not a space.
    while bnd.last() == Some(&b' ') {
        bnd.pop();
    }
    if bnd.is_empty() {
        bnd.push(b'B');
    }
    let prefix = br#"multipart/form-data; note="a\"; boundary=x"; boundary="#;
    let content_type = if bnd.iter().any(|&b| !is_tchar(b)) {
        [&prefix[..], b"\"", &bnd[..], b"\""].concat()
    } else {
        [&prefix[..], &bnd[..]].concat()
    };
    assert!(is_multipart(&content_type));
    match boundary(&content_type) {
        Ok(b) => assert_eq!(b, bnd, "boundary of {}", content_type.escape_ascii()),
        Err(_) => panic!("boundary rejected: {}", content_type.escape_ascii()),
    }

    let delim = [b"--", &bnd[..]].concat();
    let mut body = delim.clone();
    let mut sent = Vec::new();
    let mut disposition_end = None;
    let mut media_end = None;
    for p in form.parts.iter().take(MAX_PARTS) {
        let mut name = quoted(p.name);
        if name.value.is_empty() {
            name = Quoted {
                wire: b"n".to_vec(),
                value: b"n".to_vec(),
            };
        }
        let filename = p.filename.map(quoted);
        let mut disposition = [
            b"form-data; note=\"; name=x\"; name=\"",
            &name.wire[..],
            b"\"",
        ]
        .concat();
        if let Some(f) = &filename {
            disposition.extend_from_slice(b"; filename=\"");
            disposition.extend_from_slice(&f.wire);
            disposition.push(b'"');
        }
        let mut headers = vec![("Content-Disposition".to_owned(), disposition)];
        match p.content_type {
            MediaKind::None => {}
            MediaKind::Empty => {
                headers.push(("Content-Type".to_owned(), Vec::new()));
            }
            MediaKind::Plain(raw) => {
                let mut sub: Vec<u8> = raw
                    .iter()
                    .copied()
                    .filter(|&b| is_tchar(b))
                    .take(16)
                    .collect();
                if sub.is_empty() {
                    sub.extend_from_slice(b"plain");
                }
                let media = [b"text/".as_slice(), &sub].concat();
                headers.push(("Content-Type".to_owned(), media));
            }
            MediaKind::Commented(raw) => {
                let note = quoted(raw);
                let media = [
                    b"text/plain (a; b); note=\"".as_slice(),
                    &note.wire,
                    br#"" (hint (a\)b))"#,
                ]
                .concat();
                headers.push(("Content-Type".to_owned(), media));
            }
            MediaKind::Multiple { first, second } => {
                let first = quoted(first);
                let second = quoted(second);
                headers.push((
                    "Content-Type".to_owned(),
                    [b"text/plain; note=\"".as_slice(), &first.wire, b"\""].concat(),
                ));
                headers.push((
                    "Content-Type".to_owned(),
                    [
                        b"application/octet-stream; note=\"".as_slice(),
                        &second.wire,
                        b"\"",
                    ]
                    .concat(),
                ));
            }
        }
        for (n, v) in p.headers.iter().take(MAX_EXTRA_HEADERS) {
            let n: String = n
                .iter()
                .filter(|&&b| is_tchar(b))
                .map(|&b| b as char)
                .collect();
            if n.is_empty()
                || n.eq_ignore_ascii_case("content-disposition")
                || n.eq_ignore_ascii_case("content-type")
            {
                continue;
            }
            headers.push((n, value_bytes(v)));
        }
        let mut part = Vec::new();
        for (n, v) in &headers {
            part.extend_from_slice(n.as_bytes());
            part.extend_from_slice(b": ");
            part.extend_from_slice(v);
            if n == "Content-Disposition" {
                // The CRLF before this part is not in the body yet.
                disposition_end = Some(body.len() + 2 + part.len());
            } else if n == "Content-Type" && v.contains(&b';') {
                media_end = Some(body.len() + 2 + part.len());
            }
            part.extend_from_slice(b"\r\n");
        }
        part.extend_from_slice(b"\r\n");
        part.extend_from_slice(p.data);
        // A client picks a boundary that no line of a part starts with, RFC 2046 section 5.1.1.
        if part
            .windows(delim.len() + 1)
            .any(|w| w[0] == b'\n' && w[1..] == delim[..])
        {
            return;
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(&part);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(&delim);
        sent.push(Sent {
            name: name.value,
            filename: filename.map(|f| f.value),
            headers,
            data: p.data,
        });
    }
    body.extend_from_slice(b"--\r\n");

    if let Some(end) = disposition_end {
        for suffix in [
            b"; (copy) NAME=x".as_slice(),
            b"; foo=a\"b; (c)NAME=y".as_slice(),
        ] {
            let duplicate = [&body[..end], suffix, &body[end..]];
            assert_eq!(
                rapira_fuzz::parse(&duplicate, &bnd, &LIMITS).err(),
                Some(StatusCode::BAD_REQUEST)
            );
        }
    }
    if let Some(end) = media_end {
        let duplicate = [&body[..end], b"; (copy) NOTE=x", &body[end..]];
        assert_eq!(
            rapira_fuzz::parse(&duplicate, &bnd, &LIMITS).err(),
            Some(StatusCode::BAD_REQUEST)
        );
    }

    let ctx = body.escape_ascii();
    let whole = rapira_fuzz::parse(&[&body[..]], &bnd, &LIMITS);
    let parts = rapira_fuzz::split(&body);
    let lens: Vec<usize> = parts.iter().map(|p| p.len()).collect();
    rapira_fuzz::assert_same_parse(
        format_args!("parts {lens:?} of {ctx}"),
        &whole,
        &rapira_fuzz::parse(&parts, &bnd, &LIMITS),
    );
    let single: Vec<&[u8]> = body.chunks(1).collect();
    rapira_fuzz::assert_same_parse(
        format_args!("single bytes of {ctx}"),
        &whole,
        &rapira_fuzz::parse(&single, &bnd, &LIMITS),
    );
    let got = match whole {
        Ok(got) => got,
        Err(status) => panic!("{status}: {ctx}"),
    };
    let mut fields = got.fields.iter();
    let mut files = got.files.iter();
    for s in &sent {
        match &s.filename {
            None => {
                let f = fields
                    .next()
                    .unwrap_or_else(|| panic!("missing field: {ctx}"));
                let headers: Vec<HeaderValues> = got.field_headers(f).map(header_values).collect();
                assert_eq!(got.field_name(f), s.name, "field name: {ctx}");
                assert_eq!(got.field_value(f), s.data, "field value: {ctx}");
                assert_eq!(headers, grouped(&s.headers), "field headers: {ctx}");
            }
            Some(filename) => {
                let f = files
                    .next()
                    .unwrap_or_else(|| panic!("missing file: {ctx}"));
                let media = s
                    .headers
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
                    .map(|(_, v)| v.clone())
                    .filter(|v| !v.is_empty());
                let headers: Vec<HeaderValues> = got.file_headers(f).map(header_values).collect();
                assert_eq!(got.file_name(f), s.name, "file name: {ctx}");
                assert_eq!(
                    got.file_client_filename(f),
                    filename.as_slice(),
                    "client filename: {ctx}"
                );
                assert_eq!(
                    got.file_client_media_type(f),
                    media.as_deref(),
                    "client media type: {ctx}"
                );
                assert_eq!(headers, grouped(&s.headers), "file headers: {ctx}");
                assert_eq!(f.size, s.data.len() as u64, "file size: {ctx}");
                let spooled = std::fs::read(f.file.path()).expect("spooled file");
                assert_eq!(spooled, s.data, "spooled bytes: {ctx}");
            }
        }
    }
    assert!(fields.next().is_none(), "extra field: {ctx}");
    assert!(files.next().is_none(), "extra file: {ctx}");
});
