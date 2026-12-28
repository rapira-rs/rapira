use std::path::PathBuf;
use std::sync::{Arc, Weak};

use http::StatusCode;

use super::*;

fn field_uploads(limits: Limits) -> Arc<Uploads> {
    Arc::new(Uploads {
        limits,
        lock: Weak::new(),
        _cleanup: rapira_sapi::exit::register(|| {}),
    })
}

#[derive(Debug, PartialEq)]
struct HeaderValues {
    name: String,
    values: Vec<Vec<u8>>,
}

fn owned_headers(h: HeaderRef<'_>) -> HeaderValues {
    HeaderValues {
        name: h.name().to_owned(),
        values: h.values().map(<[u8]>::to_vec).collect(),
    }
}

fn limits() -> Limits {
    Limits {
        dir: PathBuf::new(),
        max_file_size: 2 * 1024 * 1024,
        max_field_size: 256 * 1024,
        max_files: 20,
        max_parts: 1024,
        max_part_headers: 32,
    }
}

/// Feeds the pieces in order and ends the body.
fn parse(pieces: &[&[u8]], boundary: &[u8], limits: &Limits) -> Result<MultipartBody, StatusCode> {
    let mut parser = Parser::new(boundary, field_uploads(limits.clone()), None);
    for piece in pieces {
        parser.feed(piece)?;
    }
    parser.finish()
}

fn ok(body: &[u8]) -> MultipartBody {
    parse(&[body], b"B", &limits()).unwrap_or_else(|_| panic!("expected a parse"))
}

/// The status of the rejection.
fn rejected(body: &[u8], l: &Limits) -> u16 {
    match parse(&[body], b"B", l) {
        Err(status) => status.as_u16(),
        Ok(_) => panic!("expected a rejection"),
    }
}

#[test]
fn lf_only_lines_preamble_and_padding_are_tolerated() {
    let body =
        b"preamble to ignore\n--B \t\ncontent-disposition: form-data; name=x\n\nv\n--B--\nepilogue";
    let mb = ok(body);
    assert_eq!(mb.fields.len(), 1);
    assert_eq!(mb.field_value(&mb.fields[0]), b"v");
}

#[test]
fn quoted_boundary_and_charset_field_parse() {
    let ct = br#"multipart/form-data; note="a\"; boundary=other"; boundary="B""#;
    assert_eq!(boundary(ct).unwrap().as_ref(), b"B");
    let body = b"--B\r\ncontent-disposition: form-data; note=\"; name=x\"; name=\"_charset_\"\r\n\r\nutf-8\r\n--B--";
    let mb = ok(body);
    assert_eq!(mb.field_name(&mb.fields[0]), b"_charset_");
}

#[test]
fn zero_part_body_is_a_valid_empty_multipart() {
    let mb = ok(b"--B--");
    assert!(mb.fields.is_empty() && mb.files.is_empty());
}

/// A close-delimiter is `--boundary--`, then padding and a line ending or the end of the body (RFC 2046 §5.1.1).
#[test]
fn close_dashes_with_trailing_junk_are_content_not_close() {
    let body = b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nbefore\r\n--B--junk\r\nafter\r\n--B--";
    let mb = ok(body);
    assert_eq!(mb.fields.len(), 1);
    assert_eq!(
        mb.field_value(&mb.fields[0]),
        b"before\r\n--B--junk\r\nafter"
    );
}

/// A delimiter line is the line ending, `--boundary`, optional `--`, padding and a line ending (RFC 2046 §5.1.1). Every other byte sequence is content.
#[test]
fn content_keeps_the_bytes_that_are_not_a_delimiter_line() {
    struct Case {
        name: &'static str,
        content: &'static [u8],
        want: &'static [u8],
    }
    let cases = [
        Case {
            name: "a CR before the line ending",
            content: b"v\r\r\n--B--",
            want: b"v\r",
        },
        Case {
            name: "one dash after the delimiter bytes",
            content: b"a\r\n--B-\r\nb\r\n--B--",
            want: b"a\r\n--B-\r\nb",
        },
        Case {
            name: "a CR without a LF after the delimiter bytes",
            content: b"a\r\n--B\rb\r\n--B--",
            want: b"a\r\n--B\rb",
        },
        Case {
            name: "junk after the padding of a close-delimiter",
            content: b"a\r\n--B-- x\r\n--B--",
            want: b"a\r\n--B-- x",
        },
        Case {
            name: "delimiter bytes inside a line",
            content: b"a--B--\r\n--B--",
            want: b"a--B--",
        },
        Case {
            name: "a part of the delimiter bytes at a line start",
            content: b"a\r\n--\r\n-\r\n--B--",
            want: b"a\r\n--\r\n-",
        },
        Case {
            name: "an empty content",
            content: b"\r\n--B--",
            want: b"",
        },
        Case {
            name: "a content that ends with a line ending",
            content: b"a\r\n\r\n--B--",
            want: b"a\r\n",
        },
        Case {
            name: "a bare LF before the delimiter line",
            content: b"a\r\n\n--B--",
            want: b"a\r\n",
        },
    ];
    let head = b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\n";
    for case in cases {
        let body = [head.as_slice(), case.content].concat();
        let mb = ok(&body);
        assert_eq!(mb.field_value(&mb.fields[0]), case.want, "{}", case.name);
    }
}

#[test]
fn close_delimiter_padding_and_epilogue_forms_stay_accepted() {
    struct Case {
        name: &'static str,
        close: &'static [u8],
    }
    let cases = [
        Case {
            name: "padding at the end of the body",
            close: b"--B-- \t",
        },
        Case {
            name: "line ending and epilogue",
            close: b"--B--\r\nepilogue",
        },
        Case {
            name: "padding, line ending and epilogue",
            close: b"--B-- \t\r\nepilogue",
        },
    ];
    let field = b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n";
    for case in cases {
        let body = [field.as_slice(), case.close].concat();
        let mb = ok(&body);
        assert_eq!(mb.field_value(&mb.fields[0]), b"v", "{}", case.name);
    }
}

/// The contract shape of FormField and UploadedFile `$headers`: one entry per name in first-seen order, the values in field line order, names compared byte for byte.
#[test]
fn part_headers_group_by_name() {
    struct Case {
        name: &'static str,
        body: &'static [u8],
        want: &'static [(&'static str, &'static [&'static [u8]])],
    }
    let cases = [
        Case {
            name: "a repeated name gives one entry with the values in line order",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\nx-a: 2\r\nx-a: 1\r\n\r\nv\r\n--B--",
            want: &[
                ("content-disposition", &[b"form-data; name=x"]),
                ("x-a", &[b"2", b"1"]),
            ],
        },
        Case {
            name: "two names keep first-seen order",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\nx-b: 1\r\nx-a: 2\r\nx-b: 3\r\n\r\nv\r\n--B--",
            want: &[
                ("content-disposition", &[b"form-data; name=x"]),
                ("x-b", &[b"1", b"3"]),
                ("x-a", &[b"2"]),
            ],
        },
        Case {
            name: "two names that differ only in case stay two entries",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\nX-A: 1\r\nx-a: 2\r\n\r\nv\r\n--B--",
            want: &[
                ("content-disposition", &[b"form-data; name=x"]),
                ("X-A", &[b"1"]),
                ("x-a", &[b"2"]),
            ],
        },
        Case {
            name: "part headers keep comments and quoted parentheses",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain (a; b); charset=\"utf-8\" (hint (a\\)b)); note=\"(a;b)\"\r\n\r\nv\r\n--B--",
            want: &[
                ("content-disposition", &[b"form-data; name=x"]),
                ("content-type", &[b"text/plain (a; b); charset=\"utf-8\" (hint (a\\)b)); note=\"(a;b)\""]),
            ],
        },
        Case {
            name: "part headers allow quoted parentheses, empty segments, and many extensions",
            body: b"--B\r\ncontent-disposition: form-data; name=\"a(b)\"; ; p1=1; p2=2; p3=3; p4=4; p5=5; p6=6; p7=7; p8=8; p9=9; p10=10;\r\n\r\nv\r\n--B--",
            want: &[(
                "content-disposition",
                &[b"form-data; name=\"a(b)\"; ; p1=1; p2=2; p3=3; p4=4; p5=5; p6=6; p7=7; p8=8; p9=9; p10=10;"],
            )],
        },
    ];
    for case in cases {
        let mut want = Vec::new();
        for (name, values) in case.want {
            want.push(HeaderValues {
                name: (*name).to_owned(),
                values: values.iter().map(|v| v.to_vec()).collect(),
            });
        }
        let mb = ok(case.body);
        let got: Vec<HeaderValues> = mb.field_headers(&mb.fields[0]).map(owned_headers).collect();
        assert_eq!(got, want, "{}", case.name);
    }
}

#[test]
fn malformed_bodies_reject_with_400() {
    struct Case {
        name: &'static str,
        body: &'static [u8],
    }
    let cases = [
        Case {
            name: "no opening boundary line",
            body: b"no boundary anywhere",
        },
        Case {
            name: "no closing boundary line",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nunclosed",
        },
        Case {
            name: "part without content-disposition",
            body: b"--B\r\nno-disposition: here\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "duplicated content-disposition",
            body: b"--B\r\ncontent-disposition: form-data; name=a\r\ncontent-disposition: form-data; name=b\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "duplicated name parameter",
            body: b"--B\r\ncontent-disposition: form-data; name=a; name=b\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "filename without an equals sign",
            body: b"--B\r\ncontent-disposition: form-data; filename; name=a\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "parameter without a value at the end",
            body: b"--B\r\ncontent-disposition: form-data; name=a; filename\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "repeated extension parameter after a quoted value",
            body: b"--B\r\ncontent-disposition: form-data; note=\"a; b\"; name=x; NOTE=c\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "a comment before a repeated media parameter",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain; charset=utf-8; (copy) CHARSET=ascii\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "an open comment in the part media type",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain; charset=utf-8 (a\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "unquoted quote before commented duplicate name",
            body: b"--B\r\ncontent-disposition: form-data; foo=a\"b; name=x; (c)NAME=y\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "unquoted quote before commented duplicate media parameter",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain; foo=a\"b; charset=utf-8; (c)CHARSET=ascii\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "unquoted quote before unclosed comment",
            body: b"--B\r\ncontent-disposition: form-data; foo=a\"b; name=x; (unclosed=1\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "unmatched closing parenthesis in part media type",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain )\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "unmatched closing parenthesis after media parameter",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain; charset=utf-8)\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "comment splitting a parameter name",
            body: b"--B\r\ncontent-disposition: form-data; name=x; na(c)me=y\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "unclosed quote in part disposition",
            body: b"--B\r\ncontent-disposition: form-data; name=\"a\\\"\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "repeated extension parameter in inline buffer",
            body: b"--B\r\ncontent-disposition: form-data; name=x; p1=1; p2=2; P2=0\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "repeated extension parameter beyond inline capacity",
            body: b"--B\r\ncontent-disposition: form-data; name=x; p1=1; p2=2; p3=3; p4=4; p5=5; p6=6; p7=7; p8=8; p9=9; P1=0\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "repeated tenth extension parameter beyond inline capacity",
            body: b"--B\r\ncontent-disposition: form-data; name=x; p1=1; p2=2; p3=3; p4=4; p5=5; p6=6; p7=7; p8=8; p9=9; P9=0\r\n\r\nv\r\n--B--",
        },
        Case {
            name: "part without a header/body separator",
            body: b"--B\r\nheaderwithoutseparator",
        },
        Case {
            name: "close-delimiter inside the header section",
            body: b"--B\r\nx: y\r\n--B--",
        },
        Case {
            name: "delimiter line directly after the empty line",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\n--B--",
        },
        Case {
            name: "CR without a LF after the close-delimiter",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--B--\r",
        },
    ];
    let l = limits();
    for case in cases {
        assert_eq!(rejected(case.body, &l), 400, "{}", case.name);
    }
}

#[test]
fn invalid_multipart_parameters_reject_with_400() {
    struct Case {
        name: &'static str,
        content_type: &'static [u8],
    }
    let cases = [
        Case {
            name: "no boundary parameter",
            content_type: b"multipart/form-data",
        },
        Case {
            name: "empty boundary parameter",
            content_type: b"multipart/form-data; boundary=",
        },
        Case {
            name: "a second boundary with the same value",
            content_type: br#"multipart/form-data; boundary=B; BOUNDARY="B""#,
        },
        Case {
            name: "repeated extension parameter around the boundary",
            content_type: b"multipart/form-data; x=A; boundary=B; X=C",
        },
        Case {
            name: "commented duplicate boundary",
            content_type: b"multipart/form-data; boundary=B; (copy) BOUNDARY=C",
        },
        Case {
            name: "comment after unquoted boundary",
            content_type: b"multipart/form-data; boundary=B (comment)",
        },
        Case {
            name: "comma-separated second boundary",
            content_type: b"multipart/form-data; boundary=B, Boundary=C",
        },
        Case {
            name: "comma-folded media type after boundary",
            content_type: b"multipart/form-data; boundary=EVIL, text/plain",
        },
        Case {
            name: "trailing bytes after quoted boundary",
            content_type: br#"multipart/form-data; boundary="B"x"#,
        },
        Case {
            name: "unclosed quoted boundary",
            content_type: br#"multipart/form-data; boundary="B"#,
        },
        Case {
            name: "missing equals sign after boundary",
            content_type: b"multipart/form-data; boundary=B; filename",
        },
        Case {
            name: "empty parameter name after boundary",
            content_type: b"multipart/form-data; boundary=B; =x",
        },
    ];
    for case in cases {
        let status = boundary(case.content_type)
            .map(|_| ())
            .map_err(|s| s.as_u16());
        assert_eq!(status, Err(400), "{}", case.name);
    }
}

#[test]
fn limits_reject_with_413() {
    struct Case {
        name: &'static str,
        limits: Limits,
        body: &'static [u8],
    }
    let cases = [
        Case {
            name: "field part over max_field_size",
            limits: Limits {
                max_field_size: 2,
                ..limits()
            },
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\ntoolong\r\n--B--",
        },
        Case {
            name: "part count over max_parts",
            limits: Limits {
                max_parts: 1,
                ..limits()
            },
            body: b"--B\r\ncontent-disposition: form-data; name=a\r\n\r\n1\r\n--B\r\ncontent-disposition: form-data; name=b\r\n\r\n2\r\n--B--",
        },
    ];
    for case in cases {
        assert_eq!(rejected(case.body, &case.limits), 413, "{}", case.name);
    }
}

#[test]
fn the_multipart_trigger_is_exact() {
    struct Case {
        name: &'static str,
        content_type: &'static [u8],
        multipart: bool,
    }
    let cases = [
        Case {
            name: "exact media type",
            content_type: b"multipart/form-data",
            multipart: true,
        },
        Case {
            name: "upper case",
            content_type: b"MULTIPART/FORM-DATA",
            multipart: true,
        },
        Case {
            name: "space before the parameters",
            content_type: b"multipart/form-data ; boundary=x",
            multipart: true,
        },
        Case {
            name: "longer subtype",
            content_type: b"multipart/form-data-foo",
            multipart: false,
        },
        Case {
            name: "other multipart subtype",
            content_type: b"multipart/mixed; boundary=x",
            multipart: false,
        },
        Case {
            name: "other media type",
            content_type: b"text/plain",
            multipart: false,
        },
    ];
    for case in cases {
        assert_eq!(
            is_multipart(case.content_type),
            case.multipart,
            "{}",
            case.name
        );
    }
}

#[test]
fn non_utf8_boundary_bytes_round_trip() {
    let b = boundary(b"multipart/form-data; boundary=RAP\xff\xfeIRA").unwrap();
    assert_eq!(b.as_ref(), b"RAP\xff\xfeIRA");
    let mut body = Vec::new();
    body.extend_from_slice(b"--RAP\xff\xfeIRA\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--RAP\xff\xfeIRA--");
    let mb = parse(&[&body], &b, &limits())
        .map_err(|_| ())
        .expect("parses");
    assert_eq!(mb.field_value(&mb.fields[0]), b"v");
}

/// Compares two parse results field by field, with the bytes of each spooled file.
fn assert_same(
    case: &str,
    want: &Result<MultipartBody, StatusCode>,
    got: &Result<MultipartBody, StatusCode>,
) {
    match (want, got) {
        (Ok(want), Ok(got)) => {
            assert_eq!(want.fields.len(), got.fields.len(), "{case}: field count");
            for (w, g) in want.fields.iter().zip(&got.fields) {
                let wh: Vec<HeaderValues> = want.field_headers(w).map(owned_headers).collect();
                let gh: Vec<HeaderValues> = got.field_headers(g).map(owned_headers).collect();
                assert_eq!(
                    (want.field_name(w), want.field_value(w), wh),
                    (got.field_name(g), got.field_value(g), gh),
                    "{case}: field"
                );
            }
            assert_eq!(
                want.files.len(),
                0,
                "{case}: unit tests cover in-memory fields"
            );
            assert_eq!(
                got.files.len(),
                0,
                "{case}: unit tests cover in-memory fields"
            );
        }
        (Err(w), Err(g)) => assert_eq!(w, g, "{case}: rejection"),
        _ => panic!("{case}: one parse is Ok and the other is a rejection"),
    }
}

/// Each split of a body gives the result of the one-part body. The test splits at every position and into single-byte parts.
#[test]
fn split_bodies_parse_the_same() {
    struct Case {
        name: &'static str,
        body: &'static [u8],
        max_field_size: usize,
    }
    let cases = [
        Case {
            name: "two fields",
            body: b"--B\r\ncontent-disposition: form-data; name=a\r\n\r\none\r\n--B\r\ncontent-disposition: form-data; name=b\r\n\r\ntwo\r\n--B--",
            max_field_size: 256 * 1024,
        },
        Case {
            name: "LF-only lines, preamble and padding",
            body: b"preamble to ignore\n--B \t\ncontent-disposition: form-data; name=x\n\nv\n--B--\nepilogue",
            max_field_size: 256 * 1024,
        },
        Case {
            name: "close padding at the end of the body",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--B-- \t",
            max_field_size: 256 * 1024,
        },
        Case {
            name: "close line ending and epilogue",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--B--\r\nepilogue",
            max_field_size: 256 * 1024,
        },
        Case {
            name: "close padding, line ending and epilogue",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--B-- \t\r\nepilogue",
            max_field_size: 256 * 1024,
        },
        Case {
            name: "boundary-like line inside a value",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nbefore\r\n--B--junk\r\nafter\r\n--B--",
            max_field_size: 256 * 1024,
        },
        Case {
            name: "part without a header/body separator",
            body: b"--B\r\nheaderwithoutseparator\r\n--B--",
            max_field_size: 256 * 1024,
        },
        Case {
            name: "delimiter line directly after the empty line",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\n--B--",
            max_field_size: 256 * 1024,
        },
        Case {
            name: "CR, dash and delimiter look-alike lines inside a value",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\r\n--B-\r\n--B\rb\r\n--\r\n-\r\n--B-- x\r\n\n--B--",
            max_field_size: 256 * 1024,
        },
        Case {
            name: "CR without a LF after the close-delimiter",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--B--\r",
            max_field_size: 256 * 1024,
        },
        Case {
            name: "oversized field with trailing delimiter look-alike and no closing boundary",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nab\r\n--Bx",
            max_field_size: 2,
        },
        Case {
            name: "field at exact limit with trailing unclosed partial delimiter",
            body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nab\r\n--B",
            max_field_size: 2,
        },
    ];
    for case in cases {
        let l = Limits {
            max_field_size: case.max_field_size,
            ..limits()
        };
        let whole = parse(&[case.body], b"B", &l);
        for at in 1..case.body.len() {
            let (head, tail) = case.body.split_at(at);
            let name = format!("{} split at {at}", case.name);
            assert_same(&name, &whole, &parse(&[head, tail], b"B", &l));
        }
        let single: Vec<&[u8]> = case.body.chunks(1).collect();
        let name = format!("{} in single bytes", case.name);
        assert_same(&name, &whole, &parse(&single, b"B", &l));
    }
}

#[test]
fn bounded_tail_padding_and_part_header_section() {
    struct Case {
        name: &'static str,
        body: Vec<u8>,
        chunk_size: usize,
        max_field_size: usize,
        want_status: Option<u16>,
        want_field: Option<Vec<u8>>,
    }
    let pad_256 = [
        b"--B".as_slice(),
        &vec![b' '; 256],
        b"\r\ncontent-disposition: form-data; name=a\r\n\r\nok\r\n--B--",
    ]
    .concat();
    let pad_257_in_field = [
        b"--B\r\ncontent-disposition: form-data; name=a\r\n\r\nstart\r\n--B".as_slice(),
        &vec![b' '; 257],
        b"\r\n--B--",
    ]
    .concat();
    let mut want_pad_257 = b"start\r\n--B".to_vec();
    want_pad_257.extend(std::iter::repeat_n(b' ', 257));
    let pad_over_field_limit = [
        b"--B\r\ncontent-disposition: form-data; name=a\r\n\r\n--B".as_slice(),
        &vec![b' '; 4096],
        b"\r\n--B--",
    ]
    .concat();
    let huge_header = [
        b"--B\r\ncontent-disposition: form-data; name=a\r\nx-pad: ".as_slice(),
        &vec![b'h'; 65 << 10],
        b"\r\n\r\nval\r\n--B--",
    ]
    .concat();
    let unterminated_huge_header = [b"--B\r\nx-pad: ".as_slice(), &vec![b'h'; 65 << 10]].concat();

    let cases = [
        Case {
            name: "256-byte tail padding still matches delimiter",
            body: pad_256,
            chunk_size: 1024,
            max_field_size: 1024,
            want_status: None,
            want_field: Some(b"ok".to_vec()),
        },
        Case {
            name: "257-byte tail padding releases held bytes as content",
            body: pad_257_in_field,
            chunk_size: 64,
            max_field_size: 1024,
            want_status: None,
            want_field: Some(want_pad_257),
        },
        Case {
            name: "excess tail padding triggers max_field_size instead of buffering in held",
            body: pad_over_field_limit,
            chunk_size: 128,
            max_field_size: 512,
            want_status: Some(413),
            want_field: None,
        },
        Case {
            name: "single-chunk part header section over 64 KiB rejected with 413",
            body: huge_header.clone(),
            chunk_size: 128 << 10,
            max_field_size: 1024,
            want_status: Some(413),
            want_field: None,
        },
        Case {
            name: "split part header section over 64 KiB rejected with 413",
            body: huge_header,
            chunk_size: 4096,
            max_field_size: 1024,
            want_status: Some(413),
            want_field: None,
        },
        Case {
            name: "unterminated part header section over 64 KiB rejected during feed",
            body: unterminated_huge_header,
            chunk_size: 4096,
            max_field_size: 1024,
            want_status: Some(413),
            want_field: None,
        },
    ];

    for case in cases {
        let mut l = limits();
        l.max_field_size = case.max_field_size;
        let pieces: Vec<&[u8]> = case.body.chunks(case.chunk_size).collect();
        let res = parse(&pieces, b"B", &l);
        match case.want_status {
            Some(code) => {
                let Err(status) = res else {
                    panic!("{}: expected rejection {code}", case.name);
                };
                assert_eq!(status.as_u16(), code, "{}", case.name);
            }
            None => {
                let mp = res.expect(case.name);
                assert_eq!(mp.fields.len(), 1, "{}", case.name);
                assert_eq!(
                    mp.field_value(&mp.fields[0]),
                    case.want_field.as_deref().unwrap(),
                    "{}",
                    case.name
                );
            }
        }
    }
}

#[test]
fn parser_fails_fast_during_feed_before_next_boundary() {
    struct Case {
        name: &'static str,
        limits: Limits,
        chunk: &'static [u8],
        want: StatusCode,
    }
    let cases = [
        Case {
            name: "missing content-disposition rejects immediately after header blank line",
            limits: limits(),
            chunk: b"--B\r\nx-only: 1\r\n\r\nunterminated body without boundary",
            want: StatusCode::BAD_REQUEST,
        },
        Case {
            name: "too many part headers rejects immediately after header blank line",
            limits: Limits {
                max_part_headers: 1,
                ..limits()
            },
            chunk: b"--B\r\ncontent-disposition: form-data; name=a\r\nx-extra: 1\r\n\r\nbody",
            want: StatusCode::PAYLOAD_TOO_LARGE,
        },
        Case {
            name: "oversized field rejects on the chunk that crosses max_field_size",
            limits: Limits {
                max_field_size: 4,
                ..limits()
            },
            chunk: b"--B\r\ncontent-disposition: form-data; name=a\r\n\r\n1234567890",
            want: StatusCode::PAYLOAD_TOO_LARGE,
        },
        Case {
            name: "exceeding max_files rejects immediately after header blank line",
            limits: Limits {
                max_files: 0,
                ..limits()
            },
            chunk: b"--B\r\ncontent-disposition: form-data; name=f; filename=a.txt\r\n\r\npayload",
            want: StatusCode::PAYLOAD_TOO_LARGE,
        },
    ];
    for case in cases {
        let mut parser = Parser::new(b"B", field_uploads(case.limits), None);
        assert_eq!(parser.feed(case.chunk), Err(case.want), "{}", case.name);
    }
}
