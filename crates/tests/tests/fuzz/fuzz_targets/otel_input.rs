//! Fuzzes PHP span and attribute normalization with spec oracles.

#![no_main]

use std::collections::{HashMap, HashSet};
use std::time::{Duration, UNIX_EPOCH};

use arbitrary::{Arbitrary, Unstructured};
use rapira_otel::normalize::{
    InvalidSpan, MAX_ARRAY_DEPTH, RawAttr, RawAttrKey, RawAttrValue, RawEvent, RawLink, RawScope,
    RawSpan, RawSpanKind, RawStatus, RawStatusCode, normalize_span,
};
use rapira_otel::opentelemetry::Value;
use rapira_otel::opentelemetry::trace::{SpanId, Status};

const HEX: &[u8; 16] = b"0123456789abcdef";

enum OwnedAttrKey {
    Int(i64),
    Bytes(Vec<u8>),
}

enum OwnedAttrValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Bytes(Vec<u8>),
    Array(Vec<(OwnedAttrKey, OwnedAttrValue)>),
    Unsupported,
}

struct OwnedAttr {
    key: OwnedAttrKey,
    value: OwnedAttrValue,
}

struct OwnedScope {
    name: Vec<u8>,
    version: Option<Vec<u8>>,
    schema_url: Option<Vec<u8>>,
    attributes: Vec<OwnedAttr>,
}

struct OwnedEvent {
    name: Vec<u8>,
    time_ns: i64,
    attributes: Vec<OwnedAttr>,
    dropped_attributes_count: i64,
}

struct OwnedLink {
    trace_id: Vec<u8>,
    span_id: Vec<u8>,
    trace_flags: i64,
    is_remote: bool,
    trace_state: Vec<u8>,
    attributes: Vec<OwnedAttr>,
    dropped_attributes_count: i64,
}

struct OwnedStatus {
    code: RawStatusCode,
    description: Vec<u8>,
}

struct OwnedSpan {
    trace_id: Vec<u8>,
    span_id: Vec<u8>,
    parent_span_id: Option<Vec<u8>>,
    name: Vec<u8>,
    kind: RawSpanKind,
    start_time_ns: i64,
    end_time_ns: i64,
    scope: OwnedScope,
    status: OwnedStatus,
    attributes: Vec<OwnedAttr>,
    events: Vec<Option<OwnedEvent>>,
    links: Vec<Option<OwnedLink>>,
    parent_is_remote: bool,
    trace_state: Vec<u8>,
    dropped_attributes_count: i64,
    dropped_events_count: i64,
    dropped_links_count: i64,
}

impl OwnedAttrKey {
    fn as_raw(&self) -> RawAttrKey<'_> {
        match self {
            Self::Int(n) => RawAttrKey::Int(*n),
            Self::Bytes(b) => RawAttrKey::Bytes(b),
        }
    }
}

impl OwnedAttrValue {
    fn as_raw(&self) -> RawAttrValue<'_> {
        match self {
            Self::Null => RawAttrValue::Null,
            Self::Bool(b) => RawAttrValue::Bool(*b),
            Self::Int(n) => RawAttrValue::Int(*n),
            Self::Float(f) => RawAttrValue::Float(*f),
            Self::Bytes(b) => RawAttrValue::Bytes(b),
            Self::Array(entries) => RawAttrValue::Array(
                entries
                    .iter()
                    .map(|(k, v)| (k.as_raw(), v.as_raw()))
                    .collect(),
            ),
            Self::Unsupported => RawAttrValue::Unsupported,
        }
    }
}

fn borrow_attrs(attrs: &[OwnedAttr]) -> Vec<RawAttr<'_>> {
    attrs
        .iter()
        .map(|a| RawAttr {
            key: a.key.as_raw(),
            value: a.value.as_raw(),
        })
        .collect()
}

impl OwnedSpan {
    fn as_raw(&self) -> RawSpan<'_> {
        RawSpan {
            trace_id: &self.trace_id,
            span_id: &self.span_id,
            parent_span_id: self.parent_span_id.as_deref(),
            name: &self.name,
            kind: self.kind,
            start_time_ns: self.start_time_ns,
            end_time_ns: self.end_time_ns,
            scope: RawScope {
                name: &self.scope.name,
                version: self.scope.version.as_deref(),
                schema_url: self.scope.schema_url.as_deref(),
                attributes: borrow_attrs(&self.scope.attributes),
            },
            status: RawStatus {
                code: self.status.code,
                description: &self.status.description,
            },
            attributes: borrow_attrs(&self.attributes),
            events: self
                .events
                .iter()
                .map(|entry| {
                    entry.as_ref().map(|ev| RawEvent {
                        name: &ev.name,
                        time_ns: ev.time_ns,
                        attributes: borrow_attrs(&ev.attributes),
                        dropped_attributes_count: ev.dropped_attributes_count,
                    })
                })
                .collect(),
            links: self
                .links
                .iter()
                .map(|entry| {
                    entry.as_ref().map(|link| RawLink {
                        trace_id: &link.trace_id,
                        span_id: &link.span_id,
                        trace_flags: link.trace_flags,
                        is_remote: link.is_remote,
                        trace_state: &link.trace_state,
                        attributes: borrow_attrs(&link.attributes),
                        dropped_attributes_count: link.dropped_attributes_count,
                    })
                })
                .collect(),
            parent_is_remote: self.parent_is_remote,
            trace_state: &self.trace_state,
            dropped_attributes_count: self.dropped_attributes_count,
            dropped_events_count: self.dropped_events_count,
            dropped_links_count: self.dropped_links_count,
        }
    }
}

fn is_lower_hex(raw: &[u8], expected_len: usize, allow_zero: bool) -> bool {
    raw.len() == expected_len
        && raw.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && (allow_zero || raw.iter().any(|&b| b != b'0'))
}

fn gen_hex_or_raw(u: &mut Unstructured<'_>, byte_len: usize) -> arbitrary::Result<Vec<u8>> {
    let mode: u8 = u.arbitrary()?;
    match mode % 4 {
        0 => {
            let mut raw = vec![0u8; byte_len];
            u.fill_buffer(&mut raw)?;
            if raw.iter().all(|&b| b == 0) {
                raw[0] = 1;
            }
            let mut hex = Vec::with_capacity(byte_len * 2);
            for b in raw {
                hex.push(HEX[(b >> 4) as usize]);
                hex.push(HEX[(b & 0x0f) as usize]);
            }
            Ok(hex)
        }
        1 => Ok(vec![b'0'; byte_len * 2]),
        _ => Vec::<u8>::arbitrary(u),
    }
}

fn gen_attr_key(u: &mut Unstructured<'_>) -> arbitrary::Result<OwnedAttrKey> {
    if bool::arbitrary(u)? {
        Ok(OwnedAttrKey::Int(i64::arbitrary(u)?))
    } else {
        Ok(OwnedAttrKey::Bytes(Vec::<u8>::arbitrary(u)?))
    }
}

fn gen_attr_value(u: &mut Unstructured<'_>, depth: usize) -> arbitrary::Result<OwnedAttrValue> {
    let limit = if depth >= 8 { 6 } else { 7 };
    match u.int_in_range(0..=limit)? {
        0 => Ok(OwnedAttrValue::Null),
        1 => Ok(OwnedAttrValue::Bool(bool::arbitrary(u)?)),
        2 => Ok(OwnedAttrValue::Int(i64::arbitrary(u)?)),
        3 => Ok(OwnedAttrValue::Float(f64::arbitrary(u)?)),
        4 => Ok(OwnedAttrValue::Bytes(Vec::<u8>::arbitrary(u)?)),
        5 => Ok(OwnedAttrValue::Unsupported),
        _ => {
            let len = u.int_in_range(0..=6)?;
            let mut items = Vec::with_capacity(len);
            for _ in 0..len {
                let k = gen_attr_key(u)?;
                let v = gen_attr_value(u, depth + 1)?;
                items.push((k, v));
            }
            Ok(OwnedAttrValue::Array(items))
        }
    }
}

fn gen_attrs(u: &mut Unstructured<'_>) -> arbitrary::Result<Vec<OwnedAttr>> {
    let len = u.int_in_range(0..=24)?;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        out.push(OwnedAttr {
            key: gen_attr_key(u)?,
            value: gen_attr_value(u, 0)?,
        });
    }
    Ok(out)
}

fn gen_span(u: &mut Unstructured<'_>) -> arbitrary::Result<OwnedSpan> {
    let trace_id = gen_hex_or_raw(u, 16)?;
    let span_id = gen_hex_or_raw(u, 8)?;
    let parent_span_id = if bool::arbitrary(u)? {
        Some(gen_hex_or_raw(u, 8)?)
    } else {
        None
    };
    let kind = match u.int_in_range(0..=4)? {
        0 => RawSpanKind::Internal,
        1 => RawSpanKind::Server,
        2 => RawSpanKind::Client,
        3 => RawSpanKind::Producer,
        _ => RawSpanKind::Consumer,
    };
    let status_code = match u.int_in_range(0..=2)? {
        0 => RawStatusCode::Unset,
        1 => RawStatusCode::Ok,
        _ => RawStatusCode::Error,
    };
    let ev_len = u.int_in_range(0..=4)?;
    let mut events = Vec::with_capacity(ev_len);
    for _ in 0..ev_len {
        if bool::arbitrary(u)? {
            events.push(Some(OwnedEvent {
                name: Vec::<u8>::arbitrary(u)?,
                time_ns: i64::arbitrary(u)?,
                attributes: gen_attrs(u)?,
                dropped_attributes_count: i64::arbitrary(u)?,
            }));
        } else {
            events.push(None);
        }
    }
    let link_len = u.int_in_range(0..=4)?;
    let mut links = Vec::with_capacity(link_len);
    for _ in 0..link_len {
        if bool::arbitrary(u)? {
            links.push(Some(OwnedLink {
                trace_id: gen_hex_or_raw(u, 16)?,
                span_id: gen_hex_or_raw(u, 8)?,
                trace_flags: i64::arbitrary(u)?,
                is_remote: bool::arbitrary(u)?,
                trace_state: Vec::<u8>::arbitrary(u)?,
                attributes: gen_attrs(u)?,
                dropped_attributes_count: i64::arbitrary(u)?,
            }));
        } else {
            links.push(None);
        }
    }

    Ok(OwnedSpan {
        trace_id,
        span_id,
        parent_span_id,
        name: Vec::<u8>::arbitrary(u)?,
        kind,
        start_time_ns: i64::arbitrary(u)?,
        end_time_ns: i64::arbitrary(u)?,
        scope: OwnedScope {
            name: Vec::<u8>::arbitrary(u)?,
            version: bool::arbitrary(u)?
                .then(|| Vec::<u8>::arbitrary(u))
                .transpose()?,
            schema_url: bool::arbitrary(u)?
                .then(|| Vec::<u8>::arbitrary(u))
                .transpose()?,
            attributes: gen_attrs(u)?,
        },
        status: OwnedStatus {
            code: status_code,
            description: Vec::<u8>::arbitrary(u)?,
        },
        attributes: gen_attrs(u)?,
        events,
        links,
        parent_is_remote: bool::arbitrary(u)?,
        trace_state: Vec::<u8>::arbitrary(u)?,
        dropped_attributes_count: i64::arbitrary(u)?,
        dropped_events_count: i64::arbitrary(u)?,
        dropped_links_count: i64::arbitrary(u)?,
    })
}

fn assert_unique_non_empty_keys<'a>(
    attrs: impl IntoIterator<Item = &'a rapira_otel::opentelemetry::KeyValue>,
) {
    let mut seen = HashSet::new();
    for kv in attrs {
        let key = kv.key.as_str();
        assert!(!key.is_empty(), "empty attribute key leaked");
        assert!(seen.insert(key), "duplicate attribute key `{key}`");
    }
}

fn is_owned_list(entries: &[(OwnedAttrKey, OwnedAttrValue)]) -> bool {
    entries
        .iter()
        .enumerate()
        .all(|(i, (k, _))| matches!(k, OwnedAttrKey::Int(n) if *n == i as i64))
}

fn is_scalar_homogeneous_list(entries: &[(OwnedAttrKey, OwnedAttrValue)]) -> bool {
    if !is_owned_list(entries) {
        return false;
    }
    if entries.is_empty() {
        return true;
    }
    entries
        .iter()
        .all(|(_, v)| matches!(v, OwnedAttrValue::Bool(_)))
        || entries
            .iter()
            .all(|(_, v)| matches!(v, OwnedAttrValue::Int(_)))
        || entries
            .iter()
            .all(|(_, v)| matches!(v, OwnedAttrValue::Int(_) | OwnedAttrValue::Float(_)))
        || entries
            .iter()
            .all(|(_, v)| matches!(v, OwnedAttrValue::Bytes(_)))
}

fn has_unsupported_or_deep(val: &OwnedAttrValue, depth: usize) -> bool {
    match val {
        OwnedAttrValue::Unsupported => true,
        OwnedAttrValue::Array(entries) => {
            depth >= MAX_ARRAY_DEPTH
                || entries
                    .iter()
                    .any(|(_, v)| has_unsupported_or_deep(v, depth + 1))
        }
        _ => false,
    }
}

fn fuzz_normalize(rest: &[u8]) {
    let mut u = Unstructured::new(rest);
    let Ok(raw) = gen_span(&mut u) else {
        return;
    };

    let valid_tid = is_lower_hex(&raw.trace_id, 32, false);
    let valid_sid = is_lower_hex(&raw.span_id, 16, false);
    let valid_parent = raw
        .parent_span_id
        .as_deref()
        .is_some_and(|p| is_lower_hex(p, 16, false));

    let mut json_fallback_keys: HashMap<String, bool> = HashMap::new();
    for attr in &raw.attributes {
        let key = match &attr.key {
            OwnedAttrKey::Int(n) => n.to_string(),
            OwnedAttrKey::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
        };
        if key.is_empty() {
            continue;
        }
        if has_unsupported_or_deep(&attr.value, 1) {
            continue;
        }
        match &attr.value {
            OwnedAttrValue::Null => {
                json_fallback_keys.remove(&key);
            }
            OwnedAttrValue::Array(entries) if !is_scalar_homogeneous_list(entries) => {
                json_fallback_keys.insert(key, is_owned_list(entries));
            }
            _ => {
                json_fallback_keys.remove(&key);
            }
        }
    }

    let got = normalize_span(raw.as_raw());
    if !valid_tid {
        assert_eq!(got.unwrap_err(), InvalidSpan::TraceId);
        return;
    }
    if !valid_sid {
        assert_eq!(got.unwrap_err(), InvalidSpan::SpanId);
        return;
    }

    let span = got.expect("valid trace_id and span_id must normalize");
    assert!(span.span_context.is_valid());
    assert!(span.span_context.is_sampled());
    assert!(!span.span_context.is_remote());

    if valid_parent {
        assert_ne!(span.parent_span_id, SpanId::INVALID);
        assert_eq!(span.parent_span_is_remote, raw.parent_is_remote);
    } else {
        assert_eq!(span.parent_span_id, SpanId::INVALID);
        assert!(!span.parent_span_is_remote);
    }

    let want_start = UNIX_EPOCH
        .checked_add(Duration::from_nanos(
            u64::try_from(raw.start_time_ns).unwrap_or(0),
        ))
        .unwrap_or(UNIX_EPOCH);
    let want_end = UNIX_EPOCH
        .checked_add(Duration::from_nanos(
            u64::try_from(raw.end_time_ns).unwrap_or(0),
        ))
        .unwrap_or(UNIX_EPOCH);
    assert_eq!(span.start_time, want_start);
    assert_eq!(span.end_time, want_end);

    match raw.status.code {
        RawStatusCode::Unset => assert_eq!(span.status, Status::Unset),
        RawStatusCode::Ok => assert_eq!(span.status, Status::Ok),
        RawStatusCode::Error => {
            assert_eq!(
                span.status,
                Status::error(String::from_utf8_lossy(&raw.status.description).into_owned())
            );
        }
    }

    assert_unique_non_empty_keys(span.attributes.iter());
    assert_unique_non_empty_keys(span.instrumentation_scope.attributes());
    let mut seen_json_keys: HashMap<String, bool> = HashMap::new();
    for kv in &span.attributes {
        if let Some(&want_list) = json_fallback_keys.get(kv.key.as_str()) {
            let Value::String(s) = &kv.value else {
                panic!(
                    "non-homogeneous array `{}` must encode to JSON string",
                    kv.key.as_str()
                );
            };
            let parsed: serde_json::Value = serde_json::from_str(s.as_str()).unwrap_or_else(|e| {
                panic!(
                    "invalid JSON in `{}` ({}): {e}",
                    kv.key.as_str(),
                    s.as_str()
                )
            });
            if want_list {
                assert!(
                    parsed.is_array(),
                    "0-indexed list `{}` must encode as JSON array, got {}",
                    kv.key.as_str(),
                    s.as_str()
                );
            } else {
                assert!(
                    parsed.is_object(),
                    "associative array `{}` must encode as JSON object, got {}",
                    kv.key.as_str(),
                    s.as_str()
                );
            }
            seen_json_keys.insert(kv.key.as_str().to_owned(), want_list);
        }
    }
    assert_eq!(seen_json_keys, json_fallback_keys);

    for ev in &span.events.events {
        assert!(ev.timestamp >= UNIX_EPOCH);
        assert_unique_non_empty_keys(ev.attributes.iter());
    }
    for link in &span.links.links {
        assert_unique_non_empty_keys(link.attributes.iter());
    }

    let valid_link_count = raw
        .links
        .iter()
        .filter(|entry| {
            entry.as_ref().is_some_and(|l| {
                is_lower_hex(&l.trace_id, 32, true) && is_lower_hex(&l.span_id, 16, true)
            })
        })
        .count();
    assert_eq!(span.links.links.len(), valid_link_count);
    let dropped_links_min = u32::try_from(
        u64::try_from(raw.dropped_links_count)
            .unwrap_or(0)
            .saturating_add((raw.links.len() - valid_link_count) as u64),
    )
    .unwrap_or(u32::MAX);
    assert_eq!(span.links.dropped_count, dropped_links_min);
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    fuzz_normalize(data);
});
