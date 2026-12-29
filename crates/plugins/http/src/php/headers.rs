//! The head table walk, the content-length split and the trailer denylist.

use super::*;

/// Fields that may not travel in a trailer section per RFC 9110 §6.5.1; unknown fields pass.
/// https://www.rfc-editor.org/rfc/rfc9110#section-6.5.1
const TRAILER_FORBIDDEN: &[&str] = &[
    "age",
    "authorization",
    "cache-control",
    "connection",
    "content-encoding",
    "content-language",
    "content-length",
    "content-location",
    "content-range",
    "content-type",
    "cookie",
    "date",
    "expect",
    "expires",
    "forwarded",
    "host",
    "if-match",
    "if-modified-since",
    "if-none-match",
    "if-range",
    "if-unmodified-since",
    "keep-alive",
    "location",
    "max-forwards",
    "pragma",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "range",
    "retry-after",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "vary",
    "via",
    "warning",
    "www-authenticate",
];

pub(super) fn forbidden_trailer(name: &str) -> bool {
    TRAILER_FORBIDDEN
        .iter()
        .any(|f| name.eq_ignore_ascii_case(f))
}

pub(super) struct SplitHead {
    pub(super) headers: HeaderMap,
    pub(super) declared_cl: Result<Option<u64>, &'static CStr>,
    pub(super) has_hop_by_hop: bool,
}

/// Builds a `SplitHead` in one pass, extracting `Content-Length` and flagging hop-by-hop fields before insertion.
pub(super) struct HeadBuilder {
    headers: HeaderMap,
    hint_cap: usize,
    declared_cl: Result<Option<u64>, &'static CStr>,
    has_hop_by_hop: bool,
}

impl HeadBuilder {
    pub(super) fn with_capacity(cap: usize) -> Self {
        Self {
            headers: HeaderMap::new(),
            hint_cap: cap,
            declared_cl: Ok(None),
            has_hop_by_hop: false,
        }
    }

    pub(super) fn push(&mut self, name: HeaderName, value: HeaderValue) {
        if name == http::header::CONTENT_LENGTH {
            let parsed = crate::intake::parse_content_length(value.as_bytes().trim_ascii());
            match (&mut self.declared_cl, parsed) {
                (Ok(None), Some(len)) => self.declared_cl = Ok(Some(len)),
                (Ok(Some(_)), _) => self.declared_cl = Err(c"content-length may not repeat"),
                (Ok(None), None) => {
                    self.declared_cl = Err(c"content-length must be a non-negative integer");
                }
                (Err(_), _) => {}
            }
            return;
        }
        if !self.has_hop_by_hop && crate::responder::is_hop_by_hop(&name) {
            self.has_hop_by_hop = true;
        }
        if self.headers.is_empty() && self.hint_cap > 0 {
            if let Ok(map) = HeaderMap::try_with_capacity(self.hint_cap.min(1 << 14)) {
                self.headers = map;
            }
            self.hint_cap = 0;
        }
        self.headers.append(name, value);
    }

    pub(super) fn finish(self) -> SplitHead {
        SplitHead {
            headers: self.headers,
            declared_cl: self.declared_cl,
            has_hop_by_hop: self.has_hop_by_hop,
        }
    }
}

/// A name outside the RFC 9110 `tchar` set or a value byte outside the field-value set is an error. `HeaderName::from_bytes` and `HeaderValue::from_bytes` apply these sets, as on the classic path.
/// https://www.rfc-editor.org/rfc/rfc9110#section-5.6.2
/// https://www.rfc-editor.org/rfc/rfc9110#section-5.5
/// # Safety
/// `ht` is NULL or a live array. ZPP owns the entries.
pub(super) unsafe fn visit_head_table(
    ht: *mut HashTable,
    mut visit: impl FnMut(HeaderName, HeaderValue),
) -> Result<(), &'static CStr> {
    if ht.is_null() {
        return Ok(());
    }
    unsafe {
        for zend::Entry { key, val: list } in zend::entries(ht) {
            let zend::Key::Str(str_key) = key else {
                return Err(c"header name is not representable on the wire");
            };
            let Ok(name) = HeaderName::from_bytes(zend::zstr_bytes(str_key)) else {
                return Err(c"header name is not representable on the wire");
            };
            if zend::zval_type(list) != IS_ARRAY {
                return Err(c"each header entry must be a list of strings");
            }
            let mut pending: Option<HeaderValue> = None;
            for zend::Entry { val: item, .. } in zend::entries((*list).value.arr) {
                if zend::zval_type(item) != IS_STRING {
                    return Err(c"header value is not representable on the wire");
                }
                let Ok(value) = HeaderValue::from_bytes(zend::zstr_bytes((*item).value.str_))
                else {
                    return Err(c"header value is not representable on the wire");
                };
                if let Some(prev) = pending.replace(value) {
                    visit(name.clone(), prev);
                }
            }
            if let Some(last) = pending {
                visit(name, last);
            }
        }
    }
    Ok(())
}

/// Collects a PHP head array into a `SplitHead` in one pass with pre-sized header storage.
/// # Safety
/// `ht` is NULL or a live array. ZPP owns the entries.
pub(super) unsafe fn walk_response_head(ht: *mut HashTable) -> Result<SplitHead, &'static CStr> {
    if ht.is_null() {
        return Ok(HeadBuilder::with_capacity(0).finish());
    }
    let count = unsafe { (*ht).nNumOfElements as usize };
    if count == 0 {
        return Ok(HeadBuilder::with_capacity(0).finish());
    }
    let mut builder = HeadBuilder::with_capacity(count);
    unsafe {
        visit_head_table(ht, |name, value| builder.push(name, value))?;
    }
    Ok(builder.finish())
}

/// Validates and optionally collects PHP trailer headers before any Zend throw can bail out.
/// # Safety
/// `ht` is a live array. ZPP owns the entries.
pub(super) unsafe fn walk_trailers(
    ht: *mut HashTable,
    collect: bool,
) -> Result<Option<HeaderMap>, &'static CStr> {
    let mut map = collect.then(HeaderMap::new);
    let mut forbidden = false;
    unsafe {
        visit_head_table(ht, |name, value| {
            forbidden |= forbidden_trailer(name.as_str());
            if let Some(map) = &mut map {
                map.append(name, value);
            }
        })?;
    }
    if forbidden {
        return Err(
            c"the field may not travel in a trailer section: framing, routing, authentication, request modifiers, response controls and content format stay in the head",
        );
    }
    Ok(map.filter(|m| !m.is_empty()))
}

/// Validates and optionally collects an interim `103` head before any Zend throw can bail out.
/// # Safety
/// `ht` is NULL or a live array. ZPP owns the entries.
pub(super) unsafe fn walk_interim_head(
    ht: *mut HashTable,
    collect: bool,
) -> Result<Option<HeaderMap>, &'static CStr> {
    let mut interim = collect.then(HeaderMap::new);
    unsafe {
        visit_head_table(ht, |name, value| {
            if let Some(map) = &mut interim {
                map.append(name, value);
            }
        })?;
    }
    if let Some(map) = &mut interim {
        crate::responder::strip_hop_by_hop(map, crate::responder::WireProtocol::Http1);
    }
    Ok(interim)
}
