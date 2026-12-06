//! Passes request headers through the unsafe field name drop to the `HTTP_*` variables of `$_SERVER` in the classic and worker modes. The input is one `name:value` field per line.

#![no_main]

use http::header::COOKIE;
use rapira_fuzz::safe_name;
use rapira_http::intake::drop_unsafe_field_names;
use rapira_sapi::callbacks::{CgiHeaders, with_cgi_header_name};

/// Fields that do not combine into a list, so the first line gives the value: https://www.rfc-editor.org/rfc/rfc9110#section-5.3
const SINGLETONS: [&str; 6] = [
    "authorization",
    "proxy-authorization",
    "content-type",
    "content-length",
    "referer",
    "from",
];

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let sent = rapira_fuzz::header_map(data);
    let mut headers = sent.clone();
    drop_unsafe_field_names(&mut headers);

    let mut want = Vec::new();
    for name in sent.keys().filter(|n| safe_name(n)) {
        let var = format!(
            "HTTP_{}",
            name.as_str().to_ascii_uppercase().replace('-', "_")
        );
        let values: Vec<&[u8]> = sent.get_all(name).iter().map(|v| v.as_bytes()).collect();
        let value = if SINGLETONS.contains(&name.as_str()) {
            values[0].to_vec()
        } else if name == COOKIE {
            // https://www.rfc-editor.org/rfc/rfc6265#section-4.2.1
            values.join(&b"; "[..])
        } else {
            values.join(&b", "[..])
        };
        want.push((var, value.escape_ascii().to_string()));
    }
    let mut got = Vec::new();
    CgiHeaders::new(headers).visit_unique(|field, value| {
        with_cgi_header_name(field, &mut |name| {
            got.push((
                String::from_utf8_lossy(name).into_owned(),
                value.escape_ascii().to_string(),
            ));
        });
    });
    // The order does not matter, because the names are distinct.
    got.sort();
    want.sort();
    assert_eq!(got, want);
});
