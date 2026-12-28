//! Normalization of PHP-submitted spans per the `Rapira\OpenTelemetry` contract.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::NumBuffer;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opentelemetry::trace::{
    Event, Link, SpanContext, SpanId, SpanKind, Status, TraceFlags, TraceId, TraceState,
};
use opentelemetry::{Array, InstrumentationScope, KeyValue, StringValue, Value};
use opentelemetry_sdk::trace::{SpanData, SpanEvents, SpanLinks};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};

/// Recursion limit for nested PHP attribute arrays to guard the stack and break cycles.
///
/// Depth is 1-based at the top-level attribute array, so 63 nested arrays succeed and 64 drop.
pub const MAX_ARRAY_DEPTH: usize = 64;

/// Attribute lists up to this length deduplicate linearly without allocating a `HashMap`.
const SMALL_ATTR_MAP_LIMIT: usize = 16;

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
pub struct RawStatus<'a> {
    pub code: RawStatusCode,
    pub description: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawAttrKey<'a> {
    Int(i64),
    Bytes(&'a [u8]),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RawAttrValue<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Bytes(&'a [u8]),
    Array(Vec<(RawAttrKey<'a>, RawAttrValue<'a>)>),
    Unsupported,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawAttr<'a> {
    pub key: RawAttrKey<'a>,
    pub value: RawAttrValue<'a>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawScope<'a> {
    pub name: &'a [u8],
    pub version: Option<&'a [u8]>,
    pub schema_url: Option<&'a [u8]>,
    pub attributes: Vec<RawAttr<'a>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawEvent<'a> {
    pub name: &'a [u8],
    pub time_ns: i64,
    pub attributes: Vec<RawAttr<'a>>,
    pub dropped_attributes_count: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawLink<'a> {
    pub trace_id: &'a [u8],
    pub span_id: &'a [u8],
    pub trace_flags: i64,
    pub is_remote: bool,
    pub trace_state: &'a [u8],
    pub attributes: Vec<RawAttr<'a>>,
    pub dropped_attributes_count: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawSpan<'a> {
    pub trace_id: &'a [u8],
    pub span_id: &'a [u8],
    pub parent_span_id: Option<&'a [u8]>,
    pub name: &'a [u8],
    pub kind: RawSpanKind,
    pub start_time_ns: i64,
    pub end_time_ns: i64,
    pub scope: RawScope<'a>,
    pub status: RawStatus<'a>,
    pub attributes: Vec<RawAttr<'a>>,
    /// `None` represents a non-`Event` array item dropped and counted by the host.
    pub events: Vec<Option<RawEvent<'a>>>,
    /// `None` represents a non-`Link` array item dropped and counted by the host.
    pub links: Vec<Option<RawLink<'a>>>,
    pub parent_is_remote: bool,
    pub trace_state: &'a [u8],
    pub dropped_attributes_count: i64,
    pub dropped_events_count: i64,
    pub dropped_links_count: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidSpan {
    TraceId,
    SpanId,
}

struct NormalizedParent {
    span_id: SpanId,
    is_remote: bool,
}

struct NormalizedAttrs {
    attrs: Vec<KeyValue>,
    dropped: u64,
}

/// Normalizes a PHP span into an OpenTelemetry `SpanData` record without rejecting attributes or counts.
pub fn normalize_span(raw: RawSpan<'_>) -> Result<SpanData, InvalidSpan> {
    let Some(trace_id) = parse_hex_trace_id(raw.trace_id, false) else {
        tracing::warn!(
            target: "otel",
            trace_id = %String::from_utf8_lossy(raw.trace_id),
            "dropping PHP span with invalid traceId"
        );
        return Err(InvalidSpan::TraceId);
    };
    let Some(span_id) = parse_hex_span_id(raw.span_id, false) else {
        tracing::warn!(
            target: "otel",
            span_id = %String::from_utf8_lossy(raw.span_id),
            "dropping PHP span with invalid spanId"
        );
        return Err(InvalidSpan::SpanId);
    };

    let parent = match raw.parent_span_id {
        None => NormalizedParent {
            span_id: SpanId::INVALID,
            is_remote: false,
        },
        Some(bytes) => match parse_hex_span_id(bytes, false) {
            Some(id) => NormalizedParent {
                span_id: id,
                is_remote: raw.parent_is_remote,
            },
            None => {
                tracing::warn!(
                    target: "otel",
                    parent_span_id = %String::from_utf8_lossy(bytes),
                    "ignoring invalid or all-zero parentSpanId; exporting span as root"
                );
                NormalizedParent {
                    span_id: SpanId::INVALID,
                    is_remote: false,
                }
            }
        },
    };

    let trace_state = parse_trace_state(raw.trace_state);
    let span_context = SpanContext::new(trace_id, span_id, TraceFlags::SAMPLED, false, trace_state);

    let span_attrs = normalize_attributes(&raw.attributes, true);
    let dropped_attributes_count = add_dropped(raw.dropped_attributes_count, span_attrs.dropped);

    let mut events_vec = Vec::with_capacity(raw.events.len());
    let mut dropped_events_host = 0u64;
    for entry in &raw.events {
        match entry {
            Some(ev) => {
                let ev_attrs = normalize_attributes(&ev.attributes, true);
                events_vec.push(Event::new(
                    bytes_to_string(ev.name),
                    nanos_to_system_time(ev.time_ns),
                    ev_attrs.attrs,
                    add_dropped(ev.dropped_attributes_count, ev_attrs.dropped),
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
    for entry in &raw.links {
        let Some(link) = entry else {
            dropped_links_host += 1;
            continue;
        };
        let (Some(l_tid), Some(l_sid)) = (
            parse_hex_trace_id(link.trace_id, true),
            parse_hex_span_id(link.span_id, true),
        ) else {
            dropped_links_host += 1;
            continue;
        };
        let l_sc = SpanContext::new(
            l_tid,
            l_sid,
            TraceFlags::new(link.trace_flags as u8),
            link.is_remote,
            parse_trace_state(link.trace_state),
        );
        let l_attrs = normalize_attributes(&link.attributes, true);
        links_vec.push(Link::new(
            l_sc,
            l_attrs.attrs,
            add_dropped(link.dropped_attributes_count, l_attrs.dropped),
        ));
    }
    let mut links = SpanLinks::default();
    links.links = links_vec;
    links.dropped_count = add_dropped(raw.dropped_links_count, dropped_links_host);

    let status = match raw.status.code {
        RawStatusCode::Unset => Status::Unset,
        RawStatusCode::Ok => Status::Ok,
        RawStatusCode::Error => Status::error(bytes_to_string(raw.status.description)),
    };

    let scope_attrs = normalize_attributes(&raw.scope.attributes, false);
    let mut scope = InstrumentationScope::builder(bytes_to_string(raw.scope.name));
    if let Some(version) = raw.scope.version {
        scope = scope.with_version(bytes_to_string(version));
    }
    if let Some(schema_url) = raw.scope.schema_url {
        scope = scope.with_schema_url(bytes_to_string(schema_url));
    }
    if !scope_attrs.attrs.is_empty() {
        scope = scope.with_attributes(scope_attrs.attrs);
    }

    Ok(SpanData {
        span_context,
        parent_span_id: parent.span_id,
        parent_span_is_remote: parent.is_remote,
        span_kind: match raw.kind {
            RawSpanKind::Internal => SpanKind::Internal,
            RawSpanKind::Server => SpanKind::Server,
            RawSpanKind::Client => SpanKind::Client,
            RawSpanKind::Producer => SpanKind::Producer,
            RawSpanKind::Consumer => SpanKind::Consumer,
        },
        name: bytes_to_string(raw.name).into(),
        start_time: nanos_to_system_time(raw.start_time_ns),
        end_time: nanos_to_system_time(raw.end_time_ns),
        attributes: span_attrs.attrs,
        dropped_attributes_count,
        events,
        links,
        status,
        instrumentation_scope: scope.build(),
    })
}

fn bytes_to_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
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
    let Ok(s) = std::str::from_utf8(raw) else {
        return TraceState::NONE;
    };
    TraceState::from_str(s).unwrap_or(TraceState::NONE)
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

fn attr_key_str<'a>(key: RawAttrKey<'a>, buf: &'a mut NumBuffer<i64>) -> Cow<'a, str> {
    match key {
        RawAttrKey::Int(n) => Cow::Borrowed(n.format_into(buf)),
        RawAttrKey::Bytes(b) => String::from_utf8_lossy(b),
    }
}

fn normalize_attributes(raw: &[RawAttr<'_>], count_drops: bool) -> NormalizedAttrs {
    if raw.is_empty() {
        return NormalizedAttrs {
            attrs: Vec::new(),
            dropped: 0,
        };
    }
    if raw.len() <= SMALL_ATTR_MAP_LIMIT {
        return normalize_attributes_small(raw, count_drops);
    }
    normalize_attributes_indexed(raw, count_drops)
}

fn normalize_attributes_small(raw: &[RawAttr<'_>], count_drops: bool) -> NormalizedAttrs {
    let mut attrs: Vec<KeyValue> = Vec::with_capacity(raw.len());
    let mut dropped = 0u64;

    for attr in raw {
        let mut buf = NumBuffer::new();
        let key = attr_key_str(attr.key, &mut buf);
        if key.is_empty() {
            if count_drops {
                dropped += 1;
            }
            continue;
        }
        if matches!(attr.value, RawAttrValue::Null) {
            if let Some(pos) = attrs.iter().position(|kv| kv.key.as_str() == key.as_ref()) {
                attrs.remove(pos);
            }
            continue;
        }
        let Ok(value) = normalize_attr_value(&attr.value) else {
            if count_drops {
                dropped += 1;
            }
            continue;
        };
        if let Some(existing) = attrs.iter_mut().find(|kv| kv.key.as_str() == key.as_ref()) {
            existing.value = value;
            if count_drops {
                dropped += 1;
            }
        } else {
            attrs.push(KeyValue::new(key.into_owned(), value));
        }
    }

    NormalizedAttrs { attrs, dropped }
}

fn normalize_attributes_indexed(raw: &[RawAttr<'_>], count_drops: bool) -> NormalizedAttrs {
    let mut slots: Vec<Option<KeyValue>> = Vec::with_capacity(raw.len());
    let mut index: HashMap<String, usize> = HashMap::with_capacity(raw.len());
    let mut dropped = 0u64;

    for attr in raw {
        let mut buf = NumBuffer::new();
        let key = attr_key_str(attr.key, &mut buf);
        if key.is_empty() {
            if count_drops {
                dropped += 1;
            }
            continue;
        }
        if matches!(attr.value, RawAttrValue::Null) {
            if let Some(slot) = index.remove(key.as_ref()) {
                slots[slot] = None;
            }
            continue;
        }
        let Ok(value) = normalize_attr_value(&attr.value) else {
            if count_drops {
                dropped += 1;
            }
            continue;
        };
        if let Some(&slot) = index.get(key.as_ref()) {
            if let Some(existing) = slots[slot].as_mut() {
                existing.value = value;
            }
            if count_drops {
                dropped += 1;
            }
        } else {
            let owned = key.into_owned();
            let slot = slots.len();
            index.insert(owned.clone(), slot);
            slots.push(Some(KeyValue::new(owned, value)));
        }
    }

    NormalizedAttrs {
        attrs: slots.into_iter().flatten().collect(),
        dropped,
    }
}

fn is_list(entries: &[(RawAttrKey<'_>, RawAttrValue<'_>)]) -> bool {
    entries
        .iter()
        .enumerate()
        .all(|(i, (k, _))| matches!(k, RawAttrKey::Int(n) if *n == i as i64))
}

enum HomogeneousList {
    Bool(Vec<bool>),
    Int(Vec<i64>),
    Float(Vec<f64>),
    String(Vec<StringValue>),
}

enum ArrayShape {
    Scalar(Array),
    JsonList,
    JsonMap,
}

fn classify_or_collect_array(entries: &[(RawAttrKey<'_>, RawAttrValue<'_>)]) -> ArrayShape {
    if entries.is_empty() {
        return ArrayShape::Scalar(Array::String(Vec::new()));
    }
    let mut list: Option<HomogeneousList> = None;
    for (i, (k, v)) in entries.iter().enumerate() {
        if !matches!(k, RawAttrKey::Int(n) if *n == i as i64) {
            return ArrayShape::JsonMap;
        }
        match (&mut list, v) {
            (None, RawAttrValue::Bool(b)) => {
                let mut items = Vec::with_capacity(entries.len());
                items.push(*b);
                list = Some(HomogeneousList::Bool(items));
            }
            (Some(HomogeneousList::Bool(items)), RawAttrValue::Bool(b)) => items.push(*b),
            (None, RawAttrValue::Int(n)) => {
                let mut items = Vec::with_capacity(entries.len());
                items.push(*n);
                list = Some(HomogeneousList::Int(items));
            }
            (Some(HomogeneousList::Int(items)), RawAttrValue::Int(n)) => items.push(*n),
            (None, RawAttrValue::Float(f)) => {
                let mut items = Vec::with_capacity(entries.len());
                items.push(*f);
                list = Some(HomogeneousList::Float(items));
            }
            (Some(HomogeneousList::Float(items)), RawAttrValue::Float(f)) => items.push(*f),
            (Some(HomogeneousList::Float(items)), RawAttrValue::Int(n)) => {
                items.push(*n as f64);
            }
            (Some(HomogeneousList::Int(ints)), RawAttrValue::Float(f)) => {
                let mut floats = Vec::with_capacity(entries.len());
                floats.extend(ints.iter().map(|&n| n as f64));
                floats.push(*f);
                list = Some(HomogeneousList::Float(floats));
            }
            (None, RawAttrValue::Bytes(b)) => {
                let mut items = Vec::with_capacity(entries.len());
                items.push(StringValue::from(bytes_to_string(b)));
                list = Some(HomogeneousList::String(items));
            }
            (Some(HomogeneousList::String(items)), RawAttrValue::Bytes(b)) => {
                items.push(StringValue::from(bytes_to_string(b)));
            }
            _ => {
                let rest_is_list = entries[i + 1..].iter().enumerate().all(
                    |(j, (rk, _))| matches!(rk, RawAttrKey::Int(n) if *n == (i + 1 + j) as i64),
                );
                return if rest_is_list {
                    ArrayShape::JsonList
                } else {
                    ArrayShape::JsonMap
                };
            }
        }
    }
    match list {
        Some(HomogeneousList::Bool(items)) => ArrayShape::Scalar(Array::Bool(items)),
        Some(HomogeneousList::Int(items)) => ArrayShape::Scalar(Array::I64(items)),
        Some(HomogeneousList::Float(items)) => ArrayShape::Scalar(Array::F64(items)),
        Some(HomogeneousList::String(items)) => ArrayShape::Scalar(Array::String(items)),
        None => ArrayShape::Scalar(Array::String(Vec::new())),
    }
}

fn normalize_attr_value(val: &RawAttrValue<'_>) -> Result<Value, ()> {
    match val {
        RawAttrValue::Null | RawAttrValue::Unsupported => Err(()),
        RawAttrValue::Bool(b) => Ok(Value::Bool(*b)),
        RawAttrValue::Int(i) => Ok(Value::I64(*i)),
        RawAttrValue::Float(f) => Ok(Value::F64(*f)),
        RawAttrValue::Bytes(b) => Ok(Value::String(StringValue::from(bytes_to_string(b)))),
        RawAttrValue::Array(entries) => normalize_array(entries),
    }
}

fn normalize_array(entries: &[(RawAttrKey<'_>, RawAttrValue<'_>)]) -> Result<Value, ()> {
    let is_list = match classify_or_collect_array(entries) {
        ArrayShape::Scalar(array) => return Ok(Value::Array(array)),
        ArrayShape::JsonList => true,
        ArrayShape::JsonMap => false,
    };
    let encoded = serde_json::to_string(&JsonArray {
        entries,
        depth: 1,
        is_list,
    })
    .map_err(|_| ())?;
    Ok(Value::String(StringValue::from(encoded)))
}

struct JsonArray<'a> {
    entries: &'a [(RawAttrKey<'a>, RawAttrValue<'a>)],
    depth: usize,
    is_list: bool,
}

struct JsonValue<'a> {
    val: &'a RawAttrValue<'a>,
    depth: usize,
}

impl Serialize for JsonArray<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.depth >= MAX_ARRAY_DEPTH {
            return Err(serde::ser::Error::custom("max array depth exceeded"));
        }
        if self.is_list {
            let mut seq = serializer.serialize_seq(Some(self.entries.len()))?;
            for (_, val) in self.entries {
                seq.serialize_element(&JsonValue {
                    val,
                    depth: self.depth + 1,
                })?;
            }
            seq.end()
        } else {
            let mut map = serializer.serialize_map(Some(self.entries.len()))?;
            for (key, val) in self.entries {
                let mut buf = NumBuffer::new();
                let key_str = attr_key_str(*key, &mut buf);
                map.serialize_entry(
                    key_str.as_ref(),
                    &JsonValue {
                        val,
                        depth: self.depth + 1,
                    },
                )?;
            }
            map.end()
        }
    }
}

impl Serialize for JsonValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.val {
            RawAttrValue::Null => serializer.serialize_unit(),
            RawAttrValue::Bool(b) => serializer.serialize_bool(*b),
            RawAttrValue::Int(i) => serializer.serialize_i64(*i),
            RawAttrValue::Float(f) => {
                if f.is_nan() {
                    serializer.serialize_str("NaN")
                } else if *f == f64::INFINITY {
                    serializer.serialize_str("Infinity")
                } else if *f == f64::NEG_INFINITY {
                    serializer.serialize_str("-Infinity")
                } else {
                    serializer.serialize_f64(*f)
                }
            }
            RawAttrValue::Bytes(b) => serializer.serialize_str(&String::from_utf8_lossy(b)),
            RawAttrValue::Array(entries) => JsonArray {
                entries,
                depth: self.depth,
                is_list: is_list(entries),
            }
            .serialize(serializer),
            RawAttrValue::Unsupported => Err(serde::ser::Error::custom("unsupported value")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_span() -> RawSpan<'static> {
        RawSpan {
            trace_id: b"4bf92f3577b34da6a3ce929d0e0e4736",
            span_id: b"00f067aa0ba902b7",
            parent_span_id: Some(b"1122334455667788"),
            name: b"GET /users",
            kind: RawSpanKind::Server,
            start_time_ns: 1_000,
            end_time_ns: 2_000,
            scope: RawScope {
                name: b"io.opentelemetry.contrib.php",
                version: Some(b"1.0.0"),
                schema_url: Some(b"https://opentelemetry.io/schemas/1.42.0"),
                attributes: Vec::new(),
            },
            status: RawStatus {
                code: RawStatusCode::Unset,
                description: b"ignored unless error",
            },
            attributes: Vec::new(),
            events: Vec::new(),
            links: Vec::new(),
            parent_is_remote: true,
            trace_state: b"rojo=1",
            dropped_attributes_count: 0,
            dropped_events_count: 0,
            dropped_links_count: 0,
        }
    }

    fn attr_str<'a>(k: &'a str, v: &'a str) -> RawAttr<'a> {
        RawAttr {
            key: RawAttrKey::Bytes(k.as_bytes()),
            value: RawAttrValue::Bytes(v.as_bytes()),
        }
    }

    #[test]
    fn trace_and_span_id_validation_drops_invalid_and_degrades_parent() {
        struct Case {
            name: &'static str,
            mutate: fn(&mut RawSpan<'static>),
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
                mutate: |s| s.trace_id = b"4BF92F3577B34DA6A3CE929D0E0E4736",
                want_err: Some(InvalidSpan::TraceId),
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "all-zero traceId is dropped",
                mutate: |s| s.trace_id = b"00000000000000000000000000000000",
                want_err: Some(InvalidSpan::TraceId),
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "short spanId is dropped",
                mutate: |s| s.span_id = b"00f067aa",
                want_err: Some(InvalidSpan::SpanId),
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "all-zero spanId is dropped",
                mutate: |s| s.span_id = b"0000000000000000",
                want_err: Some(InvalidSpan::SpanId),
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "uppercase spanId is dropped",
                mutate: |s| s.span_id = b"00F067AA0BA902B7",
                want_err: Some(InvalidSpan::SpanId),
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "all-zero parentSpanId degrades to root and clears remote flag",
                mutate: |s| s.parent_span_id = Some(b"0000000000000000"),
                want_err: None,
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "malformed parentSpanId degrades to root and clears remote flag",
                mutate: |s| s.parent_span_id = Some(b"not-hex"),
                want_err: None,
                want_parent: None,
                want_parent_remote: false,
            },
            Case {
                name: "uppercase parentSpanId degrades to root",
                mutate: |s| s.parent_span_id = Some(b"112233445566778A"),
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
        raw.name = b"";
        raw.start_time_ns = -50;
        raw.end_time_ns = -10;
        raw.trace_state = b"bad tracestate without equals";
        raw.status = RawStatus {
            code: RawStatusCode::Ok,
            description: b"should drop",
        };
        raw.dropped_attributes_count = i64::MAX;
        raw.dropped_events_count = -3;
        raw.dropped_links_count = 2;
        raw.events = vec![
            Some(RawEvent {
                name: b"evt\xff",
                time_ns: -1,
                attributes: vec![attr_str("", "empty-key-dropped")],
                dropped_attributes_count: -5,
            }),
            None,
        ];
        raw.links = vec![
            Some(RawLink {
                trace_id: b"00000000000000000000000000000000",
                span_id: b"0000000000000000",
                trace_flags: -1, // low 8 bits = 0xff
                is_remote: true,
                trace_state: b"rojo=\xff",
                attributes: vec![],
                dropped_attributes_count: 1,
            }),
            Some(RawLink {
                trace_id: b"BAD",
                span_id: b"0000000000000000",
                trace_flags: 0,
                is_remote: false,
                trace_state: b"",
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
            description: b"boom\x80",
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
                key: RawAttrKey::Bytes(b"\xff"),
                value: RawAttrValue::Int(10),
            },
            RawAttr {
                key: RawAttrKey::Bytes(b"\xfe"),
                value: RawAttrValue::Null,
            },
            // Unseen null also does not count.
            RawAttr {
                key: RawAttrKey::Bytes(b"missing"),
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
                key: RawAttrKey::Bytes(b"dup\xff"),
                value: RawAttrValue::Bytes(b"first"),
            },
            RawAttr {
                key: RawAttrKey::Bytes(b"dup\xfe"),
                value: RawAttrValue::Bytes(b"second\xff"),
            },
            // Homogeneous empty list.
            RawAttr {
                key: RawAttrKey::Bytes(b"empty_list"),
                value: RawAttrValue::Array(vec![]),
            },
            // Homogeneous int + float promotes to f64.
            RawAttr {
                key: RawAttrKey::Bytes(b"nums"),
                value: RawAttrValue::Array(vec![
                    (RawAttrKey::Int(0), RawAttrValue::Int(1)),
                    (RawAttrKey::Int(1), RawAttrValue::Float(2.5)),
                ]),
            },
            // Map, nested structure, slashes, unicode, NaN/Inf/-Inf -> JSON string.
            RawAttr {
                key: RawAttrKey::Bytes(b"meta"),
                value: RawAttrValue::Array(vec![
                    (
                        RawAttrKey::Bytes(b"url"),
                        RawAttrValue::Bytes(b"https://rapira.rs/docs/\xc3\xa9"),
                    ),
                    (RawAttrKey::Int(7), RawAttrValue::Float(f64::NAN)),
                    (
                        RawAttrKey::Bytes(b"inf"),
                        RawAttrValue::Float(f64::INFINITY),
                    ),
                    (
                        RawAttrKey::Bytes(b"ninf"),
                        RawAttrValue::Float(f64::NEG_INFINITY),
                    ),
                    (
                        RawAttrKey::Bytes(b"mix"),
                        RawAttrValue::Array(vec![
                            (RawAttrKey::Int(0), RawAttrValue::Int(1)),
                            (RawAttrKey::Int(1), RawAttrValue::Null),
                            (RawAttrKey::Int(2), RawAttrValue::Bytes(b"x\xff")),
                        ]),
                    ),
                ]),
            },
            // Nested unencodable drops the entire attribute and counts.
            RawAttr {
                key: RawAttrKey::Bytes(b"bad_nested"),
                value: RawAttrValue::Array(vec![(
                    RawAttrKey::Int(0),
                    RawAttrValue::Array(vec![(
                        RawAttrKey::Bytes(b"obj"),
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
                key: RawAttrKey::Bytes(b"bad"),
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
                "{\"url\":\"https://rapira.rs/docs/é\",\"7\":\"NaN\",\"inf\":\"Infinity\",\"ninf\":\"-Infinity\",\"mix\":[1,null,\"x\u{FFFD}\"]}",
            )
        );
        let scope_attrs: Vec<_> = span.instrumentation_scope.attributes().cloned().collect();
        assert_eq!(scope_attrs, vec![KeyValue::new("k", "2")]);
    }

    #[test]
    fn nested_array_depth_limit_and_large_attribute_map() {
        let mut depth_ok = RawAttrValue::Int(1);
        for _ in 0..(MAX_ARRAY_DEPTH - 1) {
            depth_ok = RawAttrValue::Array(vec![(RawAttrKey::Int(0), depth_ok)]);
        }
        let depth_drop = RawAttrValue::Array(vec![(RawAttrKey::Int(0), depth_ok.clone())]);

        let mut raw = base_span();
        raw.attributes = vec![
            RawAttr {
                key: RawAttrKey::Bytes(b"depth_ok"),
                value: depth_ok,
            },
            RawAttr {
                key: RawAttrKey::Bytes(b"depth_drop"),
                value: depth_drop,
            },
        ];
        // Push past SMALL_ATTR_MAP_LIMIT to cover indexed deduplication and null removal.
        let keys: Vec<String> = (0..20).map(|i| format!("k{i}")).collect();
        for key in &keys {
            raw.attributes.push(RawAttr {
                key: RawAttrKey::Bytes(key.as_bytes()),
                value: RawAttrValue::Int(1),
            });
        }
        raw.attributes.push(RawAttr {
            key: RawAttrKey::Bytes(b"k0"),
            value: RawAttrValue::Null,
        });
        raw.attributes.push(RawAttr {
            key: RawAttrKey::Bytes(b"k1"),
            value: RawAttrValue::Int(2),
        });

        let span = normalize_span(raw).unwrap();
        // Dropped: depth_drop (1) + k1 collision (1) = 2.
        assert_eq!(span.dropped_attributes_count, 2);
        assert_eq!(
            span.attributes[0],
            KeyValue::new(
                "depth_ok",
                format!(
                    "{}1{}",
                    "[".repeat(MAX_ARRAY_DEPTH - 1),
                    "]".repeat(MAX_ARRAY_DEPTH - 1)
                )
            )
        );
        assert!(
            !span
                .attributes
                .iter()
                .any(|kv| kv.key.as_str() == "depth_drop")
        );
        assert!(!span.attributes.iter().any(|kv| kv.key.as_str() == "k0"));
        assert_eq!(
            span.attributes
                .iter()
                .find(|kv| kv.key.as_str() == "k1")
                .map(|kv| &kv.value),
            Some(&Value::I64(2))
        );
    }
}
