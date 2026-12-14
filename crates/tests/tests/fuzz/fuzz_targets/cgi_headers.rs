//! Check field filtering, grouping and custom CGI names. The input is one `name:value` field per line.

#![no_main]

use http::header::COOKIE;
use rapira_fuzz::safe_name;
use rapira_http::intake::drop_unsafe_field_names;
use rapira_sapi::callbacks::{CgiHeaders, cgi_header_name};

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

    let mut names = sent.keys().filter(|name| safe_name(name));
    CgiHeaders::new(headers).visit_unique(|field, value, long_name| {
        let name = names.next().expect("unexpected CGI field");
        assert_eq!(field, name.as_str().as_bytes(), "CGI field order");
        let values: Vec<&[u8]> = sent.get_all(name).iter().map(|v| v.as_bytes()).collect();
        let want = if SINGLETONS.contains(&name.as_str()) {
            values[0].to_vec()
        } else if name == COOKIE {
            // https://www.rfc-editor.org/rfc/rfc6265#section-4.2.1
            values.join(&b"; "[..])
        } else {
            values.join(&b", "[..])
        };
        assert_eq!(value, want);
        let expected = format!(
            "HTTP_{}",
            name.as_str().to_ascii_uppercase().replace('-', "_")
        );
        let mut stack = [0; 128];
        assert_eq!(
            cgi_header_name(field, &mut stack, long_name),
            expected.as_bytes()
        );
    });
    assert_eq!(names.next(), None);
});
