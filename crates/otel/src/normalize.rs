//! Normalization of PHP-submitted spans per the `Rapira\OpenTelemetry` contract.

use std::collections::HashMap;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opentelemetry::trace::{
    Event, Link, SpanContext, SpanId, SpanKind, Status, TraceFlags, TraceId, TraceState,
};
use opentelemetry::{Array, InstrumentationScope, KeyValue, StringValue, Value};
use opentelemetry_sdk::trace::{SpanData, SpanEvents, SpanLinks};

/// Recursion limit for nested PHP attribute arrays to guard the stack and break cycles.
const MAX_ARRAY_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawSpanKind {
    Internal,
    Server,
    Client,
    Producer,
    Consumer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawStatusCode {
    Unset,
    Ok,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawStatus {
    pub code: RawStatusCode,
    pub description: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawAttrKey {
    Int(i64),
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RawAttrValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Bytes(Vec<u8>),
    Array(Vec<(RawAttrKey, RawAttrValue)>),
    Unsupported,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawAttr {
    pub key: RawAttrKey,
    pub value: RawAttrValue,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawScope {
    pub name: Vec<u8>,
    pub version: Option<Vec<u8>>,
    pub schema_url: Option<Vec<u8>>,
    pub attributes: Vec<RawAttr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawEvent {
    pub name: Vec<u8>,
    pub time_ns: i64,
    pub attributes: Vec<RawAttr>,
    pub dropped_attributes_count: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawLink {
    pub trace_id: Vec<u8>,
    pub span_id: Vec<u8>,
    pub trace_flags: i64,
    pub is_remote: bool,
    pub trace_state: Vec<u8>,
    pub attributes: Vec<RawAttr>,
    pub dropped_attributes_count: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawSpan {
    pub trace_id: Vec<u8>,
    pub span_id: Vec<u8>,
    pub parent_span_id: Option<Vec<u8>>,
    pub name: Vec<u8>,
    pub kind: RawSpanKind,
    pub start_time_ns: i64,
    pub end_time_ns: i64,
    pub scope: RawScope,
    pub status: RawStatus,
    pub attributes: Vec<RawAttr>,
    /// `None` represents a non-`Event` array item dropped and counted by the host.
    pub events: Vec<Option<RawEvent>>,
    /// `None` represents a non-`Link` array item dropped and counted by the host.
    pub links: Vec<Option<RawLink>>,
    pub parent_is_remote: bool,
    pub trace_state: Vec<u8>,
    pub dropped_attributes_count: i64,
    pub dropped_events_count: i64,
    pub dropped_links_count: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidSpan {
    TraceId,
    SpanId,
}

/// Normalizes a PHP span into an OpenTelemetry `SpanData` record without rejecting attributes or counts.
pub fn normalize_span(raw: RawSpan) -> Result<SpanData, InvalidSpan> {
    let Some(trace_id) = parse_hex_trace_id(&raw.trace_id, false) else {
        tracing::warn!(
            target: "otel",
            trace_id = %String::from_utf8_lossy(&raw.trace_id),
            "dropping PHP span with invalid traceId"
        );
        return Err(InvalidSpan::TraceId);
    };
    let Some(span_id) = parse_hex_span_id(&raw.span_id, false) else {
        tracing::warn!(
            target: "otel",
            span_id = %String::from_utf8_lossy(&raw.span_id),
            "dropping PHP span with invalid spanId"
        );
        return Err(InvalidSpan::SpanId);
    };

    let (parent_span_id, parent_span_is_remote) = match raw.parent_span_id.as_deref() {
        None => (SpanId::INVALID, false),
        Some(bytes) => match parse_hex_span_id(bytes, false) {
            Some(id) => (id, raw.parent_is_remote),
            None => {
                tracing::warn!(
                    target: "otel",
                    parent_span_id = %String::from_utf8_lossy(bytes),
                    "ignoring invalid or all-zero parentSpanId; exporting span as root"
                );
                (SpanId::INVALID, false)
            }
        },
    };

    let trace_state = parse_trace_state(&raw.trace_state);
    let span_context = SpanContext::new(trace_id, span_id, TraceFlags::SAMPLED, false, trace_state);

    let (attributes, dropped_attr_host) = normalize_attributes(raw.attributes, true);
    let dropped_attributes_count = add_dropped(raw.dropped_attributes_count, dropped_attr_host);

    let mut events_vec = Vec::with_capacity(raw.events.len());
    let mut dropped_events_host = 0u64;
    for entry in raw.events {
        match entry {
            Some(ev) => {
                let (ev_attrs, ev_dropped) = normalize_attributes(ev.attributes, true);
                events_vec.push(Event::new(
                    into_lossy_string(ev.name),
                    nanos_to_system_time(ev.time_ns),
                    ev_attrs,
                    add_dropped(ev.dropped_attributes_count, ev_dropped),
                ));
            }
            None => dropped_events_host += 1,
        }
    }
    let mut events = SpanEvents::default();
    events.events = events_vec;
    events.dropped_count = add_dropped(raw.dropped_events_count, dropped_events_host);

    let mut links_vec = Vec::with_capacity(raw.links.len());
    let mut dropped_links_host = 0u64;
    for entry in raw.links {
        let Some(link) = entry else {
            dropped_links_host += 1;
            continue;
        };
        let (Some(l_tid), Some(l_sid)) = (
            parse_hex_trace_id(&link.trace_id, true),
            parse_hex_span_id(&link.span_id, true),
        ) else {
            dropped_links_host += 1;
            continue;
        };
        let l_sc = SpanContext::new(
            l_tid,
            l_sid,
            TraceFlags::new(link.trace_flags as u8),
            link.is_remote,
            parse_trace_state(&link.trace_state),
        );
        let (l_attrs, l_dropped) = normalize_attributes(link.attributes, true);
        links_vec.push(Link::new(
            l_sc,
            l_attrs,
            add_dropped(link.dropped_attributes_count, l_dropped),
        ));
    }
    let mut links = SpanLinks::default();
    links.links = links_vec;
    links.dropped_count = add_dropped(raw.dropped_links_count, dropped_links_host);

    let status = match raw.status.code {
        RawStatusCode::Unset => Status::Unset,
        RawStatusCode::Ok => Status::Ok,
        RawStatusCode::Error => Status::error(into_lossy_string(raw.status.description)),
    };

    let (scope_attrs, _) = normalize_attributes(raw.scope.attributes, false);
    let mut scope = InstrumentationScope::builder(into_lossy_string(raw.scope.name));
    if let Some(version) = raw.scope.version {
        scope = scope.with_version(into_lossy_string(version));
    }
    if let Some(schema_url) = raw.scope.schema_url {
        scope = scope.with_schema_url(into_lossy_string(schema_url));
    }
    if !scope_attrs.is_empty() {
        scope = scope.with_attributes(scope_attrs);
    }

    Ok(SpanData {
        span_context,
        parent_span_id,
        parent_span_is_remote,
        span_kind: match raw.kind {
            RawSpanKind::Internal => SpanKind::Internal,
            RawSpanKind::Server => SpanKind::Server,
            RawSpanKind::Client => SpanKind::Client,
            RawSpanKind::Producer => SpanKind::Producer,
            RawSpanKind::Consumer => SpanKind::Consumer,
        },
        name: into_lossy_string(raw.name).into(),
        start_time: nanos_to_system_time(raw.start_time_ns),
        end_time: nanos_to_system_time(raw.end_time_ns),
        attributes,
        dropped_attributes_count,
        events,
        links,
        status,
        instrumentation_scope: scope.build(),
    })
}

fn into_lossy_string(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

fn nanos_to_system_time(ns: i64) -> SystemTime {
    let clamped = u64::try_from(ns).unwrap_or(0);
    UNIX_EPOCH
        .checked_add(Duration::from_nanos(clamped))
        .unwrap_or(UNIX_EPOCH)
}

fn add_dropped(producer: i64, host: u64) -> u32 {
    let base = u64::try_from(producer).unwrap_or(0);
    u32::try_from(base.saturating_add(host)).unwrap_or(u32::MAX)
}

fn parse_trace_state(raw: &[u8]) -> TraceState {
    if raw.is_empty() {
        return TraceState::NONE;
    }
    let s = match std::str::from_utf8(raw) {
        Ok(s) => std::borrow::Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(raw),
    };
    TraceState::from_str(&s).unwrap_or(TraceState::NONE)
}

fn parse_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn parse_hex_bytes<const N: usize>(raw: &[u8]) -> Option<[u8; N]> {
    if raw.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, dst) in out.iter_mut().enumerate() {
        let hi = parse_hex_nibble(raw[i * 2])?;
        let lo = parse_hex_nibble(raw[i * 2 + 1])?;
        *dst = (hi << 4) | lo;
    }
    Some(out)
}

fn parse_hex_trace_id(raw: &[u8], allow_zero: bool) -> Option<TraceId> {
    let bytes = parse_hex_bytes::<16>(raw)?;
    if !allow_zero && bytes == [0u8; 16] {
        return None;
    }
    Some(TraceId::from_bytes(bytes))
}

fn parse_hex_span_id(raw: &[u8], allow_zero: bool) -> Option<SpanId> {
    let bytes = parse_hex_bytes::<8>(raw)?;
    if !allow_zero && bytes == [0u8; 8] {
        return None;
    }
    Some(SpanId::from_bytes(bytes))
}

fn normalize_attributes(raw: Vec<RawAttr>, count_drops: bool) -> (Vec<KeyValue>, u64) {
    let mut slots: Vec<Option<KeyValue>> = Vec::with_capacity(raw.len());
    let mut index: HashMap<String, usize> = HashMap::with_capacity(raw.len());
    let mut dropped = 0u64;

    for attr in raw {
        let key = match attr.key {
            RawAttrKey::Int(n) => n.to_string(),
            RawAttrKey::Bytes(b) => into_lossy_string(b),
        };
        if key.is_empty() {
            if count_drops {
                dropped += 1;
            }
            continue;
        }
        if matches!(attr.value, RawAttrValue::Null) {
            if let Some(slot) = index.remove(&key) {
                slots[slot] = None;
            }
            continue;
        }
        let Ok(value) = normalize_attr_value(attr.value) else {
            if count_drops {
                dropped += 1;
            }
            continue;
        };
        if let Some(&slot) = index.get(&key) {
            slots[slot] = Some(KeyValue::new(key, value));
            if count_drops {
                dropped += 1;
            }
        } else {
            let slot = slots.len();
            index.insert(key.clone(), slot);
            slots.push(Some(KeyValue::new(key, value)));
        }
    }

    (slots.into_iter().flatten().collect(), dropped)
}

fn is_list(entries: &[(RawAttrKey, RawAttrValue)]) -> bool {
    entries
        .iter()
        .enumerate()
        .all(|(i, (k, _))| matches!(k, RawAttrKey::Int(n) if *n == i as i64))
}

#[derive(Clone, Copy)]
enum ListKind {
    Bool,
    Int,
    Float,
    Bytes,
    Mixed,
}

fn classify_array(entries: &[(RawAttrKey, RawAttrValue)]) -> (bool, ListKind) {
    let mut kind: Option<ListKind> = None;
    for (i, (k, v)) in entries.iter().enumerate() {
        if !matches!(k, RawAttrKey::Int(n) if *n == i as i64) {
            return (false, ListKind::Mixed);
        }
        let next = match (kind, v) {
            (None, RawAttrValue::Bool(_)) | (Some(ListKind::Bool), RawAttrValue::Bool(_)) => {
                ListKind::Bool
            }
            (None, RawAttrValue::Int(_)) | (Some(ListKind::Int), RawAttrValue::Int(_)) => {
                ListKind::Int
            }
            (None, RawAttrValue::Float(_))
            | (Some(ListKind::Int | ListKind::Float), RawAttrValue::Float(_))
            | (Some(ListKind::Float), RawAttrValue::Int(_)) => ListKind::Float,
            (None, RawAttrValue::Bytes(_)) | (Some(ListKind::Bytes), RawAttrValue::Bytes(_)) => {
                ListKind::Bytes
            }
            _ => {
                let rest_list = entries[i + 1..].iter().enumerate().all(
                    |(j, (rk, _))| matches!(rk, RawAttrKey::Int(n) if *n == (i + 1 + j) as i64),
                );
                return (rest_list, ListKind::Mixed);
            }
        };
        kind = Some(next);
    }
    (true, kind.unwrap_or(ListKind::Mixed))
}

fn normalize_attr_value(val: RawAttrValue) -> Result<Value, ()> {
    match val {
        RawAttrValue::Null | RawAttrValue::Unsupported => Err(()),
        RawAttrValue::Bool(b) => Ok(Value::Bool(b)),
        RawAttrValue::Int(i) => Ok(Value::I64(i)),
        RawAttrValue::Float(f) => Ok(Value::F64(f)),
        RawAttrValue::Bytes(b) => Ok(Value::String(StringValue::from(into_lossy_string(b)))),
        RawAttrValue::Array(entries) => normalize_array(entries),
    }
}

fn normalize_array(entries: Vec<(RawAttrKey, RawAttrValue)>) -> Result<Value, ()> {
    if entries.is_empty() {
        return Ok(Value::Array(Array::String(Vec::new())));
    }
    let (list, kind) = classify_array(&entries);
    if list {
        match kind {
            ListKind::Bool => {
                let mut items = Vec::with_capacity(entries.len());
                for (_, v) in entries {
                    let RawAttrValue::Bool(b) = v else {
                        unreachable!();
                    };
                    items.push(b);
                }
                return Ok(Value::Array(Array::Bool(items)));
            }
            ListKind::Int => {
                let mut items = Vec::with_capacity(entries.len());
                for (_, v) in entries {
                    let RawAttrValue::Int(i) = v else {
                        unreachable!();
                    };
                    items.push(i);
                }
                return Ok(Value::Array(Array::I64(items)));
            }
            ListKind::Float => {
                let mut items = Vec::with_capacity(entries.len());
                for (_, v) in entries {
                    items.push(match v {
                        RawAttrValue::Int(i) => i as f64,
                        RawAttrValue::Float(f) => f,
                        _ => unreachable!(),
                    });
                }
                return Ok(Value::Array(Array::F64(items)));
            }
            ListKind::Bytes => {
                let mut items = Vec::with_capacity(entries.len());
                for (_, v) in entries {
                    let RawAttrValue::Bytes(b) = v else {
                        unreachable!();
                    };
                    items.push(StringValue::from(into_lossy_string(b)));
                }
                return Ok(Value::Array(Array::String(items)));
            }
            ListKind::Mixed => {}
        }
    }

    let json_val = array_to_json_with_kind(entries, 1, list)?;
    let encoded = serde_json::to_string(&json_val).map_err(|_| ())?;
    Ok(Value::String(StringValue::from(encoded)))
}

fn value_to_json(val: RawAttrValue, depth: usize) -> Result<serde_json::Value, ()> {
    match val {
        RawAttrValue::Null => Ok(serde_json::Value::Null),
        RawAttrValue::Bool(b) => Ok(serde_json::Value::Bool(b)),
        RawAttrValue::Int(i) => Ok(serde_json::Value::Number(i.into())),
        RawAttrValue::Float(f) => {
            if f.is_nan() {
                Ok(serde_json::Value::String("NaN".to_owned()))
            } else if f == f64::INFINITY {
                Ok(serde_json::Value::String("Infinity".to_owned()))
            } else if f == f64::NEG_INFINITY {
                Ok(serde_json::Value::String("-Infinity".to_owned()))
            } else {
                Ok(serde_json::Value::Number(
                    serde_json::Number::from_f64(f).expect("finite float converts to JSON"),
                ))
            }
        }
        RawAttrValue::Bytes(b) => Ok(serde_json::Value::String(into_lossy_string(b))),
        RawAttrValue::Array(entries) => {
            let list = is_list(&entries);
            array_to_json_with_kind(entries, depth, list)
        }
        RawAttrValue::Unsupported => Err(()),
    }
}

fn array_to_json_with_kind(
    entries: Vec<(RawAttrKey, RawAttrValue)>,
    depth: usize,
    list: bool,
) -> Result<serde_json::Value, ()> {
    if depth >= MAX_ARRAY_DEPTH {
        return Err(());
    }
    if list {
        let mut out = Vec::with_capacity(entries.len());
        for (_, v) in entries {
            out.push(value_to_json(v, depth + 1)?);
        }
        return Ok(serde_json::Value::Array(out));
    }
    let mut map = serde_json::Map::with_capacity(entries.len());
    for (k, v) in entries {
        let key = match k {
            RawAttrKey::Int(i) => i.to_string(),
            RawAttrKey::Bytes(b) => into_lossy_string(b),
        };
        map.insert(key, value_to_json(v, depth + 1)?);
    }
    Ok(serde_json::Value::Object(map))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_span() -> RawSpan {
        RawSpan {
            trace_id: b"4bf92f3577b34da6a3ce929d0e0e4736".to_vec(),
            span_id: b"00f067aa0ba902b7".to_vec(),
            parent_span_id: Some(b"1122334455667788".to_vec()),
            name: b"GET /users".to_vec(),
            kind: RawSpanKind::Server,
            start_time_ns: 1_000,
            end_time_ns: 2_000,
            scope: RawScope {
                name: b"io.opentelemetry.contrib.php".to_vec(),
                version: Some(b"1.0.0".to_vec()),
                schema_url: Some(b"https://opentelemetry.io/schemas/1.42.0".to_vec()),
                attributes: Vec::new(),
            },
            status: RawStatus {
                code: RawStatusCode::Unset,
                description: b"ignored unless error".to_vec(),
            },
            attributes: Vec::new(),
            events: Vec::new(),
            links: Vec::new(),
            parent_is_remote: true,
            trace_state: b"rojo=1".to_vec(),
            dropped_attributes_count: 0,
            dropped_events_count: 0,
            dropped_links_count: 0,
        }
    }

    fn attr_str(k: &str, v: &str) -> RawAttr {
        RawAttr {
            key: RawAttrKey::Bytes(k.as_bytes().to_vec()),
            value: RawAttrValue::Bytes(v.as_bytes().to_vec()),
        }
    }

    #[test]
    fn trace_and_span_id_validation_drops_invalid_and_degrades_parent() {
        struct Case {
            name: &'static str,
            mutate: fn(&mut RawSpan),
            want_err: Option<InvalidSpan>,
            want_parent: Option<&'static str>,
            want_parent_remote: bool,
        }
        let cases = [
            Case {
                name: "valid ids and remote parent",
                mutate: |_| {},
                want_err: None,
                want_parent: Some("1122334455667788"),
                want_parent_remote: true,
            },
            Case {
                name: "uppercase traceId is dropped",
                mutate: |s| s.trace_id = b"4BF92F3577B34DA6A3CE929D0E0E4736".to_vec(),
                want_err: Some(InvalidSpan::TraceId),
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "all-zero traceId is dropped",
                mutate: |s| s.trace_id = vec![b'0'; 32],
                want_err: Some(InvalidSpan::TraceId),
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "short spanId is dropped",
                mutate: |s| s.span_id = b"00f067aa".to_vec(),
                want_err: Some(InvalidSpan::SpanId),
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "all-zero spanId is dropped",
                mutate: |s| s.span_id = vec![b'0'; 16],
                want_err: Some(InvalidSpan::SpanId),
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "uppercase spanId is dropped",
                mutate: |s| s.span_id = b"00F067AA0BA902B7".to_vec(),
                want_err: Some(InvalidSpan::SpanId),
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "all-zero parentSpanId degrades to root and clears remote flag",
                mutate: |s| s.parent_span_id = Some(vec![b'0'; 16]),
                want_err: None,
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "malformed parentSpanId degrades to root and clears remote flag",
                mutate: |s| s.parent_span_id = Some(b"not-hex".to_vec()),
                want_err: None,
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "uppercase parentSpanId degrades to root",
                mutate: |s| s.parent_span_id = Some(b"112233445566778A".to_vec()),
                want_err: None,
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "missing parentSpanId clears remote flag",
                mutate: |s| s.parent_span_id = None,
                want_err: None,
                want_parent: None,
                want_parent_remote: false,
            },
        ];

        for case in cases {
            let mut raw = base_span();
            (case.mutate)(&mut raw);
            let got = normalize_span(raw);
            match case.want_err {
                Some(want) => assert_eq!(got.unwrap_err(), want, "{}", case.name),
                None => {
                    let span = got.expect(case.name);
                    assert!(span.span_context.is_sampled(), "{}", case.name);
                    assert!(!span.span_context.is_remote(), "{}", case.name);
                    let want_parent = case
                        .want_parent
                        .map_or(SpanId::INVALID, |h| SpanId::from_hex(h).unwrap());
                    assert_eq!(span.parent_span_id, want_parent, "{}", case.name);
                    assert_eq!(
                        span.parent_span_is_remote, case.want_parent_remote,
                        "{}",
                        case.name
                    );
                }
            }
        }
    }

    #[test]
    fn scalars_times_status_tracestate_links_events_and_saturation() {
        let mut raw = base_span();
        raw.name = Vec::new();
        raw.start_time_ns = -50;
        raw.end_time_ns = -10;
        raw.trace_state = b"bad tracestate without equals".to_vec();
        raw.status = RawStatus {
            code: RawStatusCode::Ok,
            description: b"should drop".to_vec(),
        };
        raw.dropped_attributes_count = i64::MAX;
        raw.dropped_events_count = -3;
        raw.dropped_links_count = 2;
        raw.events = vec![
            Some(RawEvent {
                name: b"evt\xff".to_vec(),
                time_ns: -1,
                attributes: vec![attr_str("", "empty-key-dropped")],
                dropped_attributes_count: -5,
            }),
            None,
        ];
        raw.links = vec![
            Some(RawLink {
                trace_id: vec![b'0'; 32],
                span_id: vec![b'0'; 16],
                trace_flags: -1, // low 8 bits = 0xff
                is_remote: true,
                trace_state: b"bad tracestate without equals".to_vec(),
                attributes: vec![],
                dropped_attributes_count: 1,
            }),
            Some(RawLink {
                trace_id: b"BAD".to_vec(),
                span_id: vec![b'0'; 16],
                trace_flags: 0,
                is_remote: false,
                trace_state: Vec::new(),
                attributes: vec![],
                dropped_attributes_count: 0,
            }),
            None,
        ];

        let span = normalize_span(raw).unwrap();
        assert_eq!(span.name, "");
        assert_eq!(span.start_time, UNIX_EPOCH);
        assert_eq!(span.end_time, UNIX_EPOCH);
        assert_eq!(span.span_context.trace_state().header(), "");
        assert_eq!(span.status, Status::Ok);
        assert_eq!(span.dropped_attributes_count, u32::MAX);
        assert_eq!(span.events.events.len(), 1);
        assert_eq!(span.events.events[0].name, "evt\u{FFFD}");
        assert_eq!(span.events.events[0].timestamp, UNIX_EPOCH);
        assert_eq!(span.events.events[0].dropped_attributes_count, 1);
        assert_eq!(span.events.dropped_count, 1);
        assert_eq!(span.links.links.len(), 1);
        assert_eq!(
            span.links.links[0].span_context.trace_id(),
            TraceId::INVALID
        );
        assert_eq!(span.links.links[0].span_context.span_id(), SpanId::INVALID);
        assert_eq!(
            span.links.links[0].span_context.trace_flags(),
            TraceFlags::new(0xff)
        );
        assert!(span.links.links[0].span_context.is_remote());
        assert_eq!(span.links.links[0].span_context.trace_state().header(), "");
        assert_eq!(span.links.dropped_count, 4);

        let mut err_raw = base_span();
        err_raw.status = RawStatus {
            code: RawStatusCode::Error,
            description: b"boom\x80".to_vec(),
        };
        let err_span = normalize_span(err_raw).unwrap();
        assert_eq!(err_span.status, Status::error("boom\u{FFFD}"));
    }

    #[test]
    fn unordered_timestamps_are_exported_as_given() {
        struct Case {
            name: &'static str,
            start_ns: i64,
            end_ns: i64,
            want_start: SystemTime,
            want_end: SystemTime,
        }
        let cases = [
            Case {
                name: "end earlier than start stays unordered",
                start_ns: 5_000,
                end_ns: 1_000,
                want_start: UNIX_EPOCH + Duration::from_nanos(5_000),
                want_end: UNIX_EPOCH + Duration::from_nanos(1_000),
            },
            Case {
                name: "negative end after positive start becomes epoch",
                start_ns: 1_000,
                end_ns: -1,
                want_start: UNIX_EPOCH + Duration::from_nanos(1_000),
                want_end: UNIX_EPOCH,
            },
            Case {
                name: "negative start and positive end stay ordered",
                start_ns: -5,
                end_ns: 2_000,
                want_start: UNIX_EPOCH,
                want_end: UNIX_EPOCH + Duration::from_nanos(2_000),
            },
        ];

        for case in cases {
            let mut raw = base_span();
            raw.start_time_ns = case.start_ns;
            raw.end_time_ns = case.end_ns;
            let span = normalize_span(raw).unwrap();
            assert_eq!(span.start_time, case.want_start, "{}", case.name);
            assert_eq!(span.end_time, case.want_end, "{}", case.name);
        }
    }

    #[test]
    fn attribute_and_scope_normalization_matches_contract_rules() {
        let mut raw = base_span();
        raw.attributes = vec![
            // Null removes prior colliding key without counting as dropped.
            RawAttr {
                key: RawAttrKey::Bytes(b"\xff".to_vec()),
                value: RawAttrValue::Int(10),
            },
            RawAttr {
                key: RawAttrKey::Bytes(b"\xfe".to_vec()),
                value: RawAttrValue::Null,
            },
            // Unseen null also does not count.
            RawAttr {
                key: RawAttrKey::Bytes(b"missing".to_vec()),
                value: RawAttrValue::Null,
            },
            // Empty key drops and counts.
            attr_str("", "drop"),
            // Int key becomes decimal string.
            RawAttr {
                key: RawAttrKey::Int(42),
                value: RawAttrValue::Bool(true),
            },
            // Key collision keeps last value and counts 1 dropped.
            RawAttr {
                key: RawAttrKey::Bytes(b"dup\xff".to_vec()),
                value: RawAttrValue::Bytes(b"first".to_vec()),
            },
            RawAttr {
                key: RawAttrKey::Bytes(b"dup\xfe".to_vec()),
                value: RawAttrValue::Bytes(b"second\xff".to_vec()),
            },
            // Homogeneous empty list.
            RawAttr {
                key: RawAttrKey::Bytes(b"empty_list".to_vec()),
                value: RawAttrValue::Array(vec![]),
            },
            // Homogeneous int + float promotes to f64.
            RawAttr {
                key: RawAttrKey::Bytes(b"nums".to_vec()),
                value: RawAttrValue::Array(vec![
                    (RawAttrKey::Int(0), RawAttrValue::Int(1)),
                    (RawAttrKey::Int(1), RawAttrValue::Float(2.5)),
                ]),
            },
            // Map, nested structure, slashes, unicode, NaN/Inf/-Inf -> JSON string.
            RawAttr {
                key: RawAttrKey::Bytes(b"meta".to_vec()),
                value: RawAttrValue::Array(vec![
                    (
                        RawAttrKey::Bytes(b"url".to_vec()),
                        RawAttrValue::Bytes(b"https://rapira.rs/docs/\xc3\xa9".to_vec()),
                    ),
                    (RawAttrKey::Int(7), RawAttrValue::Float(f64::NAN)),
                    (
                        RawAttrKey::Bytes(b"inf".to_vec()),
                        RawAttrValue::Float(f64::INFINITY),
                    ),
                    (
                        RawAttrKey::Bytes(b"ninf".to_vec()),
                        RawAttrValue::Float(f64::NEG_INFINITY),
                    ),
                    (
                        RawAttrKey::Bytes(b"mix".to_vec()),
                        RawAttrValue::Array(vec![
                            (RawAttrKey::Int(0), RawAttrValue::Int(1)),
                            (RawAttrKey::Int(1), RawAttrValue::Null),
                            (RawAttrKey::Int(2), RawAttrValue::Bytes(b"x\xff".to_vec())),
                        ]),
                    ),
                ]),
            },
            // Nested unencodable drops the entire attribute and counts.
            RawAttr {
                key: RawAttrKey::Bytes(b"bad_nested".to_vec()),
                value: RawAttrValue::Array(vec![(
                    RawAttrKey::Int(0),
                    RawAttrValue::Array(vec![(
                        RawAttrKey::Bytes(b"obj".to_vec()),
                        RawAttrValue::Unsupported,
                    )]),
                )]),
            },
        ];
        // Scope drops are NOT counted anywhere.
        raw.scope.attributes = vec![
            attr_str("", "drop-me"),
            attr_str("k", "1"),
            attr_str("k", "2"),
            RawAttr {
                key: RawAttrKey::Bytes(b"bad".to_vec()),
                value: RawAttrValue::Unsupported,
            },
        ];

        let span = normalize_span(raw).unwrap();
        // Dropped: empty key (1) + dup collision (1) + bad_nested (1) = 3.
        assert_eq!(span.dropped_attributes_count, 3);
        assert_eq!(span.attributes.len(), 5);
        assert_eq!(span.attributes[0], KeyValue::new("42", true));
        assert_eq!(
            span.attributes[1],
            KeyValue::new("dup\u{FFFD}", "second\u{FFFD}")
        );
        assert_eq!(
            span.attributes[2],
            KeyValue::new("empty_list", Value::Array(Array::String(vec![])))
        );
        assert_eq!(
            span.attributes[3],
            KeyValue::new("nums", Value::Array(Array::F64(vec![1.0, 2.5])))
        );
        assert_eq!(
            span.attributes[4],
            KeyValue::new(
                "meta",
                "{\"7\":\"NaN\",\"inf\":\"Infinity\",\"mix\":[1,null,\"x\u{FFFD}\"],\"ninf\":\"-Infinity\",\"url\":\"https://rapira.rs/docs/é\"}",
            )
        );
        let scope_attrs: Vec<_> = span.instrumentation_scope.attributes().cloned().collect();
        assert_eq!(scope_attrs, vec![KeyValue::new("k", "2")]);
    }
}
