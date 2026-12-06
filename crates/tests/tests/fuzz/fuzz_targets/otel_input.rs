//! Fuzzes W3C traceparent extraction/replacement and PHP span/attribute normalization with spec oracles.
//! Byte 0 bit 0 selects the target: 0 = HTTP header propagation, 1 = PHP span normalization.

#![no_main]

use std::collections::HashSet;
use std::time::UNIX_EPOCH;

use arbitrary::{Arbitrary, Unstructured};
use rapira_otel::normalize::{
    InvalidSpan, RawAttr, RawAttrKey, RawAttrValue, RawEvent, RawLink, RawScope, RawSpan,
    RawSpanKind, RawStatus, RawStatusCode, normalize_span,
};
use rapira_otel::opentelemetry::Value;
use rapira_otel::opentelemetry::trace::{
    SpanContext, SpanId, Status, TraceContextExt, TraceFlags, TraceId, TraceState,
};
use rapira_otel::propagation::{TRACEPARENT, extract_parent, replace_traceparent};

const HEX: &[u8; 16] = b"0123456789abcdef";

fn is_lower_hex(raw: &[u8], expected_len: usize, allow_zero: bool) -> bool {
    raw.len() == expected_len
        && raw.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && (allow_zero || raw.iter().any(|&b| b != b'0'))
}

fn fuzz_propagation(flags: u8, rest: &[u8]) {
    let headers = rapira_fuzz::header_map(rest);

    let preserved: Vec<(String, Vec<Vec<u8>>)> = headers
        .keys()
        .filter(|name| *name != TRACEPARENT)
        .map(|name| {
            let values = headers
                .get_all(name)
                .iter()
                .map(|v| v.as_bytes().to_vec())
                .collect();
            (name.as_str().to_owned(), values)
        })
        .collect();

    let orig_tracestate: Vec<Vec<u8>> = headers
        .get_all("tracestate")
        .iter()
        .map(|v| v.as_bytes().to_vec())
        .collect();
    let orig_baggage: Vec<Vec<u8>> = headers
        .get_all("baggage")
        .iter()
        .map(|v| v.as_bytes().to_vec())
        .collect();

    let parent_cx = extract_parent(&headers);
    let parent_sc = parent_cx.span().span_context().clone();

    if let Some(first_tp) = headers.get(TRACEPARENT).and_then(|v| v.to_str().ok()) {
        let trimmed = first_tp.trim_matches([' ', '\t']);
        let parts: Vec<&str> = trimmed.split('-').collect();
        let valid_parts = parts.len() >= 4
            && is_lower_hex(parts[0].as_bytes(), 2, true)
            && parts[0] != "ff"
            && is_lower_hex(parts[1].as_bytes(), 32, false)
            && is_lower_hex(parts[2].as_bytes(), 16, false)
            && is_lower_hex(parts[3].as_bytes(), 2, true)
            && ((parts[0] == "00" && parts.len() == 4)
                || (parts[0] != "00" && !(parts.len() == 5 && parts[4].is_empty())));
        assert_eq!(
            parent_sc.is_valid(),
            valid_parts,
            "traceparent validation mismatch: {trimmed}"
        );
        if valid_parts {
            assert!(parent_sc.is_remote());
            let want_sampled = (u8::from_str_radix(parts[3], 16).unwrap() & 1) == 1;
            assert_eq!(parent_sc.is_sampled(), want_sampled);
        }
    } else {
        assert!(!parent_sc.is_valid());
    }

    let mut tid = [0u8; 16];
    let mut sid = [0u8; 8];
    for (i, dst) in tid.iter_mut().enumerate() {
        *dst = rest.get(i).copied().unwrap_or(0x11).max(1);
    }
    for (i, dst) in sid.iter_mut().enumerate() {
        *dst = rest.get(16 + i).copied().unwrap_or(0x22).max(1);
    }
    let trace_flags = if flags & 2 != 0 {
        TraceFlags::SAMPLED
    } else {
        TraceFlags::NOT_SAMPLED
    };
    let host_sc = SpanContext::new(
        TraceId::from_bytes(tid),
        SpanId::from_bytes(sid),
        trace_flags,
        false,
        TraceState::NONE,
    );

    let mut out = headers;
    replace_traceparent(&mut out, &host_sc);

    let tp_values: Vec<_> = out.get_all(TRACEPARENT).iter().collect();
    assert_eq!(tp_values.len(), 1, "must emit exactly one traceparent");
    let tp_bytes = tp_values[0].as_bytes();
    assert_eq!(tp_bytes.len(), 55);
    assert_eq!(&tp_bytes[..3], b"00-");
    assert_eq!(tp_bytes[35], b'-');
    assert_eq!(tp_bytes[52], b'-');
    assert!(is_lower_hex(&tp_bytes[3..35], 32, false));
    assert!(is_lower_hex(&tp_bytes[36..52], 16, false));
    assert!(is_lower_hex(&tp_bytes[53..55], 2, true));

    let re_cx = extract_parent(&out);
    let re_sc = re_cx.span().span_context().clone();
    assert_eq!(re_sc.trace_id(), host_sc.trace_id());
    assert_eq!(re_sc.span_id(), host_sc.span_id());
    assert_eq!(re_sc.is_sampled(), host_sc.is_sampled());

    let after_tracestate: Vec<Vec<u8>> = out
        .get_all("tracestate")
        .iter()
        .map(|v| v.as_bytes().to_vec())
        .collect();
    let after_baggage: Vec<Vec<u8>> = out
        .get_all("baggage")
        .iter()
        .map(|v| v.as_bytes().to_vec())
        .collect();
    assert_eq!(after_tracestate, orig_tracestate);
    assert_eq!(after_baggage, orig_baggage);

    for (name, want_vals) in preserved {
        let got_vals: Vec<Vec<u8>> = out
            .get_all(name.as_str())
            .iter()
            .map(|v| v.as_bytes().to_vec())
            .collect();
        assert_eq!(got_vals, want_vals, "header `{name}` mutated");
    }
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

fn gen_attr_key(u: &mut Unstructured<'_>) -> arbitrary::Result<RawAttrKey> {
    if bool::arbitrary(u)? {
        Ok(RawAttrKey::Int(i64::arbitrary(u)?))
    } else {
        Ok(RawAttrKey::Bytes(Vec::<u8>::arbitrary(u)?))
    }
}

fn gen_attr_value(u: &mut Unstructured<'_>, depth: usize) -> arbitrary::Result<RawAttrValue> {
    let limit = if depth >= 8 { 6 } else { 7 };
    match u.int_in_range(0..=limit)? {
        0 => Ok(RawAttrValue::Null),
        1 => Ok(RawAttrValue::Bool(bool::arbitrary(u)?)),
        2 => Ok(RawAttrValue::Int(i64::arbitrary(u)?)),
        3 => Ok(RawAttrValue::Float(f64::arbitrary(u)?)),
        4 => Ok(RawAttrValue::Bytes(Vec::<u8>::arbitrary(u)?)),
        5 => Ok(RawAttrValue::Unsupported),
        _ => {
            let len = u.int_in_range(0..=6)?;
            let mut items = Vec::with_capacity(len);
            for _ in 0..len {
                let k = gen_attr_key(u)?;
                let v = gen_attr_value(u, depth + 1)?;
                items.push((k, v));
            }
            Ok(RawAttrValue::Array(items))
        }
    }
}

fn gen_attrs(u: &mut Unstructured<'_>) -> arbitrary::Result<Vec<RawAttr>> {
    let len = u.int_in_range(0..=10)?;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        out.push(RawAttr {
            key: gen_attr_key(u)?,
            value: gen_attr_value(u, 0)?,
        });
    }
    Ok(out)
}

fn gen_span(u: &mut Unstructured<'_>) -> arbitrary::Result<RawSpan> {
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
            events.push(Some(RawEvent {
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
            links.push(Some(RawLink {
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

    Ok(RawSpan {
        trace_id,
        span_id,
        parent_span_id,
        name: Vec::<u8>::arbitrary(u)?,
        kind,
        start_time_ns: i64::arbitrary(u)?,
        end_time_ns: i64::arbitrary(u)?,
        scope: RawScope {
            name: Vec::<u8>::arbitrary(u)?,
            version: bool::arbitrary(u)?
                .then(|| Vec::<u8>::arbitrary(u))
                .transpose()?,
            schema_url: bool::arbitrary(u)?
                .then(|| Vec::<u8>::arbitrary(u))
                .transpose()?,
            attributes: gen_attrs(u)?,
        },
        status: RawStatus {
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

fn is_scalar_homogeneous_list(entries: &[(RawAttrKey, RawAttrValue)]) -> bool {
    let list = entries
        .iter()
        .enumerate()
        .all(|(i, (k, _))| matches!(k, RawAttrKey::Int(n) if *n == i as i64));
    if !list {
        return false;
    }
    if entries.is_empty() {
        return true;
    }
    entries.iter().all(|(_, v)| matches!(v, RawAttrValue::Bool(_)))
        || entries.iter().all(|(_, v)| matches!(v, RawAttrValue::Int(_)))
        || entries
            .iter()
            .all(|(_, v)| matches!(v, RawAttrValue::Int(_) | RawAttrValue::Float(_)))
        || entries.iter().all(|(_, v)| matches!(v, RawAttrValue::Bytes(_)))
}

fn has_unsupported_or_deep(val: &RawAttrValue, depth: usize) -> bool {
    match val {
        RawAttrValue::Unsupported => true,
        RawAttrValue::Array(entries) => {
            depth >= 63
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

    let mut json_fallback_keys = HashSet::new();
    for attr in &raw.attributes {
        let key = match &attr.key {
            RawAttrKey::Int(n) => n.to_string(),
            RawAttrKey::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
        };
        if key.is_empty() {
            continue;
        }
        if has_unsupported_or_deep(&attr.value, 0) {
            continue;
        }
        match &attr.value {
            RawAttrValue::Null => {
                json_fallback_keys.remove(&key);
            }
            RawAttrValue::Array(entries) if !is_scalar_homogeneous_list(entries) => {
                json_fallback_keys.insert(key);
            }
            _ => {
                json_fallback_keys.remove(&key);
            }
        }
    }

    let got = normalize_span(raw.clone());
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

    assert!(span.start_time >= UNIX_EPOCH);
    assert!(span.end_time >= UNIX_EPOCH);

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
    for kv in &span.attributes {
        if json_fallback_keys.contains(kv.key.as_str()) {
            let Value::String(s) = &kv.value else {
                panic!("non-homogeneous array `{}` must encode to JSON string", kv.key.as_str());
            };
            let parsed: serde_json::Value = serde_json::from_str(s.as_str()).unwrap_or_else(|e| {
                panic!("invalid JSON in `{}` ({}): {e}", kv.key.as_str(), s.as_str())
            });
            assert!(parsed.is_array() || parsed.is_object());
        }
    }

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
    let Some((&flags, rest)) = data.split_first() else {
        return;
    };
    if flags & 1 == 0 {
        fuzz_propagation(flags, rest);
    } else {
        fuzz_normalize(rest);
    }
});
