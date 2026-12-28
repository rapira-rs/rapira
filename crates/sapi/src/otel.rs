use std::sync::{Arc, OnceLock};

use rapira_otel::SpanSink;
use rapira_otel::normalize::{
    MAX_ARRAY_DEPTH, RawAttr, RawAttrKey, RawAttrValue, RawEvent, RawLink, RawScope, RawSpan,
    RawSpanKind, RawStatus, RawStatusCode, normalize_span,
};

use crate::{
    HashTable, IS_ARRAY, IS_DOUBLE, IS_FALSE, IS_LONG, IS_NULL, IS_OBJECT, IS_STRING, IS_TRUE,
    rapira_ce_otel_event, rapira_ce_otel_link, rapira_ce_otel_scope, rapira_ce_otel_span,
    rapira_ce_otel_span_kind, rapira_ce_otel_status, rapira_ce_otel_status_code, zend,
    zend_class_entry, zend_object, zval,
};

/// Limits visited nodes per top-level attribute to bound copy-on-write PHP array DAG traversal.
const MAX_ATTR_NODES: usize = 65_536;

static SINK: OnceLock<Arc<SpanSink>> = OnceLock::new();

pub(crate) fn set_sink(sink: Arc<SpanSink>) {
    let _ = SINK.set(sink);
}

struct ScopeSlots {
    name: u32,
    version: u32,
    schema_url: u32,
    attributes: u32,
}

struct StatusSlots {
    code: u32,
    description: u32,
}

struct EventSlots {
    name: u32,
    time: u32,
    attributes: u32,
    dropped_attributes_count: u32,
}

struct LinkSlots {
    trace_id: u32,
    span_id: u32,
    trace_flags: u32,
    is_remote: u32,
    trace_state: u32,
    attributes: u32,
    dropped_attributes_count: u32,
}

struct SpanSlots {
    trace_id: u32,
    span_id: u32,
    parent_span_id: u32,
    name: u32,
    kind: u32,
    start_time: u32,
    end_time: u32,
    scope: u32,
    status: u32,
    attributes: u32,
    events: u32,
    links: u32,
    parent_is_remote: u32,
    trace_state: u32,
    dropped_attributes_count: u32,
    dropped_events_count: u32,
    dropped_links_count: u32,
}

struct OtelSlots {
    scope: ScopeSlots,
    status: StatusSlots,
    event: EventSlots,
    link: LinkSlots,
    span: SpanSlots,
}

fn otel_slots() -> &'static OtelSlots {
    static SLOTS: OnceLock<OtelSlots> = OnceLock::new();
    SLOTS.get_or_init(|| unsafe {
        let scope_ce = rapira_ce_otel_scope;
        let status_ce = rapira_ce_otel_status;
        let event_ce = rapira_ce_otel_event;
        let link_ce = rapira_ce_otel_link;
        let span_ce = rapira_ce_otel_span;
        OtelSlots {
            scope: ScopeSlots {
                name: zend::prop_offset(scope_ce, c"name"),
                version: zend::prop_offset(scope_ce, c"version"),
                schema_url: zend::prop_offset(scope_ce, c"schemaUrl"),
                attributes: zend::prop_offset(scope_ce, c"attributes"),
            },
            status: StatusSlots {
                code: zend::prop_offset(status_ce, c"code"),
                description: zend::prop_offset(status_ce, c"description"),
            },
            event: EventSlots {
                name: zend::prop_offset(event_ce, c"name"),
                time: zend::prop_offset(event_ce, c"time"),
                attributes: zend::prop_offset(event_ce, c"attributes"),
                dropped_attributes_count: zend::prop_offset(event_ce, c"droppedAttributesCount"),
            },
            link: LinkSlots {
                trace_id: zend::prop_offset(link_ce, c"traceId"),
                span_id: zend::prop_offset(link_ce, c"spanId"),
                trace_flags: zend::prop_offset(link_ce, c"traceFlags"),
                is_remote: zend::prop_offset(link_ce, c"isRemote"),
                trace_state: zend::prop_offset(link_ce, c"traceState"),
                attributes: zend::prop_offset(link_ce, c"attributes"),
                dropped_attributes_count: zend::prop_offset(link_ce, c"droppedAttributesCount"),
            },
            span: SpanSlots {
                trace_id: zend::prop_offset(span_ce, c"traceId"),
                span_id: zend::prop_offset(span_ce, c"spanId"),
                parent_span_id: zend::prop_offset(span_ce, c"parentSpanId"),
                name: zend::prop_offset(span_ce, c"name"),
                kind: zend::prop_offset(span_ce, c"kind"),
                start_time: zend::prop_offset(span_ce, c"startTime"),
                end_time: zend::prop_offset(span_ce, c"endTime"),
                scope: zend::prop_offset(span_ce, c"scope"),
                status: zend::prop_offset(span_ce, c"status"),
                attributes: zend::prop_offset(span_ce, c"attributes"),
                events: zend::prop_offset(span_ce, c"events"),
                links: zend::prop_offset(span_ce, c"links"),
                parent_is_remote: zend::prop_offset(span_ce, c"parentIsRemote"),
                trace_state: zend::prop_offset(span_ce, c"traceState"),
                dropped_attributes_count: zend::prop_offset(span_ce, c"droppedAttributesCount"),
                dropped_events_count: zend::prop_offset(span_ce, c"droppedEventsCount"),
                dropped_links_count: zend::prop_offset(span_ce, c"droppedLinksCount"),
            },
        }
    })
}

unsafe fn prop_val(obj: *mut zend_object, offset: u32) -> *mut zval {
    unsafe { zend::deref(obj.byte_add(offset as usize).cast::<zval>()) }
}

unsafe fn read_bytes<'a>(zv: *mut zval) -> &'a [u8] {
    unsafe { read_opt_bytes(zv).unwrap_or(b"") }
}

unsafe fn read_opt_bytes<'a>(zv: *mut zval) -> Option<&'a [u8]> {
    unsafe {
        if zend::zval_type(zv) == IS_STRING {
            Some(zend::zstr_bytes((*zv).value.str_))
        } else {
            None
        }
    }
}

unsafe fn read_long(zv: *mut zval) -> i64 {
    unsafe {
        if zend::zval_type(zv) == IS_LONG {
            (*zv).value.lval
        } else {
            0
        }
    }
}

unsafe fn read_bool(zv: *mut zval) -> bool {
    unsafe { zend::zval_type(zv) == IS_TRUE }
}

unsafe fn read_object(zv: *mut zval, ce: *mut zend_class_entry) -> Option<*mut zend_object> {
    unsafe {
        if zend::zval_type(zv) != IS_OBJECT {
            return None;
        }
        let obj = (*zv).value.obj;
        zend::instanceof((*obj).ce, ce).then_some(obj)
    }
}

unsafe fn map_enum_case<T>(
    zv: *mut zval,
    ce: *mut zend_class_entry,
    default: T,
    map: fn(&[u8]) -> T,
) -> T {
    unsafe {
        let Some(obj) = read_object(zv, ce) else {
            return default;
        };
        zend::enum_case_name(obj).map_or(default, map)
    }
}

unsafe fn read_span_kind(zv: *mut zval) -> RawSpanKind {
    unsafe {
        map_enum_case(
            zv,
            rapira_ce_otel_span_kind,
            RawSpanKind::Internal,
            |name| match name {
                b"Server" => RawSpanKind::Server,
                b"Client" => RawSpanKind::Client,
                b"Producer" => RawSpanKind::Producer,
                b"Consumer" => RawSpanKind::Consumer,
                _ => RawSpanKind::Internal,
            },
        )
    }
}

unsafe fn read_status_code(zv: *mut zval) -> RawStatusCode {
    unsafe {
        map_enum_case(
            zv,
            rapira_ce_otel_status_code,
            RawStatusCode::Unset,
            |name| match name {
                b"Ok" => RawStatusCode::Ok,
                b"Error" => RawStatusCode::Error,
                _ => RawStatusCode::Unset,
            },
        )
    }
}

/// Converts a Zend hash key into a borrowed attribute key.
///
/// # Safety
/// Any `zend_string` inside `key` must remain live and immutable for `'a`.
unsafe fn raw_attr_key<'a>(key: zend::Key) -> RawAttrKey<'a> {
    match key {
        zend::Key::Str(s) => RawAttrKey::Bytes(unsafe { zend::zstr_bytes(s) }),
        zend::Key::Index(i) => RawAttrKey::Int(i as i64),
    }
}

unsafe fn read_attr_value<'a>(
    zv: *mut zval,
    depth: usize,
    top: *const HashTable,
    ancestors: &mut Vec<*const HashTable>,
    nodes: &mut usize,
) -> RawAttrValue<'a> {
    *nodes += 1;
    if *nodes > MAX_ATTR_NODES {
        return RawAttrValue::Unsupported;
    }
    unsafe {
        match zend::zval_type(zv) {
            IS_NULL => RawAttrValue::Null,
            IS_FALSE => RawAttrValue::Bool(false),
            IS_TRUE => RawAttrValue::Bool(true),
            IS_LONG => RawAttrValue::Int((*zv).value.lval),
            IS_DOUBLE => RawAttrValue::Float((*zv).value.dval),
            IS_STRING => RawAttrValue::Bytes(zend::zstr_bytes((*zv).value.str_)),
            IS_ARRAY => {
                let arr = (*zv).value.arr.cast_const();
                if depth >= MAX_ARRAY_DEPTH || arr == top || ancestors.contains(&arr) {
                    return RawAttrValue::Unsupported;
                }
                ancestors.push(arr);
                let cap = ((*arr).nNumOfElements as usize).min(MAX_ATTR_NODES - *nodes + 1);
                let mut entries = Vec::with_capacity(cap);
                for e in zend::entries((*zv).value.arr) {
                    let val = read_attr_value(e.val, depth + 1, top, ancestors, nodes);
                    if *nodes > MAX_ATTR_NODES {
                        ancestors.pop();
                        return RawAttrValue::Unsupported;
                    }
                    entries.push((raw_attr_key(e.key), val));
                }
                ancestors.pop();
                RawAttrValue::Array(entries)
            }
            _ => RawAttrValue::Unsupported,
        }
    }
}

unsafe fn read_attrs<'a>(zv: *mut zval) -> Vec<RawAttr<'a>> {
    unsafe {
        if zend::zval_type(zv) != IS_ARRAY {
            return Vec::new();
        }
        let ht = (*zv).value.arr;
        let len = (*ht).nNumOfElements as usize;
        if len == 0 {
            return Vec::new();
        }
        let top = ht.cast_const();
        let mut ancestors = Vec::new();
        let mut out = Vec::with_capacity(len);
        for e in zend::entries(ht) {
            ancestors.clear();
            let mut nodes = 0;
            out.push(RawAttr {
                key: raw_attr_key(e.key),
                value: read_attr_value(e.val, 1, top, &mut ancestors, &mut nodes),
            });
        }
        out
    }
}

unsafe fn read_scope<'a>(zv: *mut zval, s: &ScopeSlots) -> RawScope<'a> {
    unsafe {
        let Some(obj) = read_object(zv, rapira_ce_otel_scope) else {
            return RawScope {
                name: b"",
                version: None,
                schema_url: None,
                attributes: Vec::new(),
            };
        };
        RawScope {
            name: read_bytes(prop_val(obj, s.name)),
            version: read_opt_bytes(prop_val(obj, s.version)),
            schema_url: read_opt_bytes(prop_val(obj, s.schema_url)),
            attributes: read_attrs(prop_val(obj, s.attributes)),
        }
    }
}

unsafe fn read_status<'a>(zv: *mut zval, s: &StatusSlots) -> RawStatus<'a> {
    unsafe {
        let Some(obj) = read_object(zv, rapira_ce_otel_status) else {
            return RawStatus {
                code: RawStatusCode::Unset,
                description: b"",
            };
        };
        RawStatus {
            code: read_status_code(prop_val(obj, s.code)),
            description: read_bytes(prop_val(obj, s.description)),
        }
    }
}

unsafe fn read_object_list<T, S>(
    zv: *mut zval,
    ce: *mut zend_class_entry,
    slots: &S,
    read_one: unsafe fn(*mut zend_object, &S) -> T,
) -> Vec<Option<T>> {
    unsafe {
        if zend::zval_type(zv) != IS_ARRAY {
            return Vec::new();
        }
        let ht = (*zv).value.arr;
        let len = (*ht).nNumOfElements as usize;
        if len == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(len);
        for e in zend::entries(ht) {
            out.push(read_object(e.val, ce).map(|obj| read_one(obj, slots)));
        }
        out
    }
}

unsafe fn read_event<'a>(obj: *mut zend_object, s: &EventSlots) -> RawEvent<'a> {
    unsafe {
        RawEvent {
            name: read_bytes(prop_val(obj, s.name)),
            time_ns: read_long(prop_val(obj, s.time)),
            attributes: read_attrs(prop_val(obj, s.attributes)),
            dropped_attributes_count: read_long(prop_val(obj, s.dropped_attributes_count)),
        }
    }
}

unsafe fn read_link<'a>(obj: *mut zend_object, s: &LinkSlots) -> RawLink<'a> {
    unsafe {
        RawLink {
            trace_id: read_bytes(prop_val(obj, s.trace_id)),
            span_id: read_bytes(prop_val(obj, s.span_id)),
            trace_flags: read_long(prop_val(obj, s.trace_flags)),
            is_remote: read_bool(prop_val(obj, s.is_remote)),
            trace_state: read_bytes(prop_val(obj, s.trace_state)),
            attributes: read_attrs(prop_val(obj, s.attributes)),
            dropped_attributes_count: read_long(prop_val(obj, s.dropped_attributes_count)),
        }
    }
}

unsafe fn read_span<'a>(obj: *mut zend_object) -> RawSpan<'a> {
    unsafe {
        let slots = otel_slots();
        let s = &slots.span;
        RawSpan {
            trace_id: read_bytes(prop_val(obj, s.trace_id)),
            span_id: read_bytes(prop_val(obj, s.span_id)),
            parent_span_id: read_opt_bytes(prop_val(obj, s.parent_span_id)),
            name: read_bytes(prop_val(obj, s.name)),
            kind: read_span_kind(prop_val(obj, s.kind)),
            start_time_ns: read_long(prop_val(obj, s.start_time)),
            end_time_ns: read_long(prop_val(obj, s.end_time)),
            scope: read_scope(prop_val(obj, s.scope), &slots.scope),
            status: read_status(prop_val(obj, s.status), &slots.status),
            attributes: read_attrs(prop_val(obj, s.attributes)),
            events: read_object_list(
                prop_val(obj, s.events),
                rapira_ce_otel_event,
                &slots.event,
                read_event,
            ),
            links: read_object_list(
                prop_val(obj, s.links),
                rapira_ce_otel_link,
                &slots.link,
                read_link,
            ),
            parent_is_remote: read_bool(prop_val(obj, s.parent_is_remote)),
            trace_state: read_bytes(prop_val(obj, s.trace_state)),
            dropped_attributes_count: read_long(prop_val(obj, s.dropped_attributes_count)),
            dropped_events_count: read_long(prop_val(obj, s.dropped_events_count)),
            dropped_links_count: read_long(prop_val(obj, s.dropped_links_count)),
        }
    }
}

/// Converts a PHP `Rapira\OpenTelemetry\Trace\Span` object to `SpanData` and submits it to the host processor.
///
/// # Safety
/// `span` must be null or point to a live `Rapira\OpenTelemetry\Trace\Span` `zend_object` on an active PHP thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_otel_export_span(span: *mut zend_object) {
    crate::callbacks::guard((), || {
        let Some(sink) = SINK.get() else {
            return;
        };
        if span.is_null() {
            return;
        }
        // SAFETY: `span` is an instance of the final `Span` class, and all borrowed PHP string slices live until `normalize_span` finishes.
        let raw = unsafe { read_span(span) };
        match normalize_span(raw) {
            Ok(data) => sink.submit(data),
            Err(_) => sink.record_invalid_drop(),
        }
    });
}
