//! Check request metadata and the field rules for response headers and trailers.
//! The input has one `name:value` field per line.

#![no_main]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use rapira_grpc::call::{
    MetadataField, decode_context_bin, for_each_context_field, validate_response_field,
};

/// The transport-reserved names of `Context::$metadata`: https://github.com/rapira-rs/contract/blob/master/src/Grpc/Call/Context.php
const RESERVED_PREFIXES: [&str; 4] = ["grpc-", "connect-", "content-", "trailer-"];
const RESERVED_NAMES: [&str; 9] = [
    "te",
    "trailer",
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "upgrade",
    "host",
    "accept-encoding",
];

fn reserved(name: &str) -> bool {
    RESERVED_PREFIXES.iter().any(|p| name.starts_with(p)) || RESERVED_NAMES.contains(&name)
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    // ResponseMetadata checks raw PHP bytes before it checks the call state.
    for line in data.split(|&b| b == b'\n') {
        let Some((name, value)) = line.split_once(|&b| b == b':') else {
            continue;
        };
        let field = http::HeaderName::from_bytes(name).ok().filter(|n| {
            !reserved(n.as_str())
                && name
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
        });
        for binary in [false, true] {
            let want = field.as_ref().filter(|n| {
                binary == n.as_str().ends_with("-bin")
                    && (binary || value.iter().all(|b| (0x20..=0x7e).contains(b)))
            });
            let got = validate_response_field(binary, name, value);
            assert_eq!(got.as_ref().ok(), want);
        }
    }

    let headers = rapira_fuzz::header_map(data);
    let mut want = Vec::new();
    for name in headers.keys() {
        let n = name.as_str();
        if reserved(n) {
            continue;
        }
        let mut values = Vec::new();
        for v in headers.get_all(name) {
            let v = v.as_bytes();
            if !n.ends_with("-bin") {
                // A text value is printable ASCII: https://github.com/rapira-rs/contract/blob/master/src/Grpc/Metadata.php
                if v.iter().all(|b| (0x20..=0x7e).contains(b)) {
                    values.push(v.to_vec());
                }
                continue;
            }
            // Split on "," first, then decode base64 with or without padding: https://github.com/grpc/grpc/blob/master/doc/PROTOCOL-HTTP2.md#requests
            for piece in v.split(|&b| b == b',') {
                // Trim the RFC 9110 OWS around a list element: https://www.rfc-editor.org/rfc/rfc9110#section-5.6.1
                let piece = piece.trim_ascii();
                // rapira also accepts a padding that is shorter than the canonical one, because BIN_DECODE uses DecodePaddingMode::Indifferent.
                let end = piece.iter().rposition(|&b| b != b'=').map_or(0, |i| i + 1);
                let (b64, padding) = piece.split_at(end);
                if padding.len() > (4 - b64.len() % 4) % 4 {
                    continue;
                }
                if let Ok(d) = STANDARD_NO_PAD.decode(b64) {
                    values.push(d);
                }
            }
        }
        if !values.is_empty() {
            want.push(MetadataField {
                name: name.clone(),
                values,
            });
        }
    }
    let bin = decode_context_bin(&headers);
    let mut got = Vec::new();
    for_each_context_field(&headers, &bin, |key, values| {
        got.push(MetadataField {
            name: http::HeaderName::from_bytes(key.as_bytes()).expect("valid header name"),
            values: values.map(<[u8]>::to_vec).collect(),
        });
    });
    assert_eq!(got, want);
});
