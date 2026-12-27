#include "rapira_sapi_internal.h"

#include "rapira_otel_arginfo.h"

zend_class_entry *rapira_ce_otel_scope;
zend_class_entry *rapira_ce_otel_span_kind;
zend_class_entry *rapira_ce_otel_status_code;
zend_class_entry *rapira_ce_otel_status;
zend_class_entry *rapira_ce_otel_event;
zend_class_entry *rapira_ce_otel_link;
zend_class_entry *rapira_ce_otel_span;

static struct {
    const zend_property_info *name;
    const zend_property_info *version;
    const zend_property_info *schema_url;
    const zend_property_info *attributes;
} otel_scope_props;

static struct {
    const zend_property_info *code;
    const zend_property_info *description;
} otel_status_props;

static struct {
    const zend_property_info *name;
    const zend_property_info *time;
    const zend_property_info *attributes;
    const zend_property_info *dropped_attributes;
} otel_event_props;

static struct {
    const zend_property_info *trace_id;
    const zend_property_info *span_id;
    const zend_property_info *trace_flags;
    const zend_property_info *is_remote;
    const zend_property_info *trace_state;
    const zend_property_info *attributes;
    const zend_property_info *dropped_attributes;
} otel_link_props;

static struct {
    const zend_property_info *trace_id;
    const zend_property_info *span_id;
    const zend_property_info *parent_span_id;
    const zend_property_info *name;
    const zend_property_info *kind;
    const zend_property_info *start_time;
    const zend_property_info *end_time;
    const zend_property_info *scope;
    const zend_property_info *status;
    const zend_property_info *attributes;
    const zend_property_info *events;
    const zend_property_info *links;
    const zend_property_info *parent_is_remote;
    const zend_property_info *trace_state;
    const zend_property_info *dropped_attributes;
    const zend_property_info *dropped_events;
    const zend_property_info *dropped_links;
} otel_span_props;

static bool rapira_init_status(zend_object *obj, zval *code,
                               zend_string *description) {
    zval *code_slot = rapira_readonly_slot(obj, otel_status_props.code);
    if (UNEXPECTED(code_slot == NULL)) {
        return false;
    }
    if (code != NULL) {
        ZVAL_COPY(code_slot, code);
    } else {
        ZVAL_OBJ_COPY(code_slot, zend_enum_get_case_cstr(
                                     rapira_ce_otel_status_code, "Unset"));
    }
    return rapira_readonly_str_or_empty(obj, otel_status_props.description,
                                        description);
}

ZEND_METHOD(Rapira_OpenTelemetry_Scope, __construct) {
    zend_string *name = NULL;
    zend_string *version = NULL;
    zend_string *schema_url = NULL;
    zval *attributes = NULL;

    ZEND_PARSE_PARAMETERS_START(1, 4)
    Z_PARAM_STR(name)
    Z_PARAM_OPTIONAL
    Z_PARAM_STR_OR_NULL(version)
    Z_PARAM_STR_OR_NULL(schema_url)
    Z_PARAM_ARRAY(attributes)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    if (!rapira_readonly_str(obj, otel_scope_props.name, name) ||
        !rapira_readonly_str_or_null(obj, otel_scope_props.version, version) ||
        !rapira_readonly_str_or_null(obj, otel_scope_props.schema_url,
                                     schema_url) ||
        !rapira_readonly_array_or_empty(obj, otel_scope_props.attributes,
                                        attributes)) {
        RETURN_THROWS();
    }
}

ZEND_METHOD(Rapira_OpenTelemetry_Trace_Status, __construct) {
    zval *code = NULL;
    zend_string *description = NULL;

    ZEND_PARSE_PARAMETERS_START(0, 2)
    Z_PARAM_OPTIONAL
    Z_PARAM_OBJECT_OF_CLASS(code, rapira_ce_otel_status_code)
    Z_PARAM_STR(description)
    ZEND_PARSE_PARAMETERS_END();

    if (!rapira_init_status(Z_OBJ_P(ZEND_THIS), code, description)) {
        RETURN_THROWS();
    }
}

ZEND_METHOD(Rapira_OpenTelemetry_Trace_Event, __construct) {
    zend_string *name = NULL;
    zend_long time = 0;
    zval *attributes = NULL;
    zend_long dropped_attributes = 0;

    ZEND_PARSE_PARAMETERS_START(2, 4)
    Z_PARAM_STR(name)
    Z_PARAM_LONG(time)
    Z_PARAM_OPTIONAL
    Z_PARAM_ARRAY(attributes)
    Z_PARAM_LONG(dropped_attributes)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    if (!rapira_readonly_str(obj, otel_event_props.name, name) ||
        !rapira_readonly_long(obj, otel_event_props.time, time) ||
        !rapira_readonly_array_or_empty(obj, otel_event_props.attributes,
                                        attributes) ||
        !rapira_readonly_long(obj, otel_event_props.dropped_attributes,
                              dropped_attributes)) {
        RETURN_THROWS();
    }
}

ZEND_METHOD(Rapira_OpenTelemetry_Trace_Link, __construct) {
    zend_string *trace_id = NULL;
    zend_string *span_id = NULL;
    zend_long trace_flags = 0;
    bool is_remote = false;
    zend_string *trace_state = NULL;
    zval *attributes = NULL;
    zend_long dropped_attributes = 0;

    ZEND_PARSE_PARAMETERS_START(2, 7)
    Z_PARAM_STR(trace_id)
    Z_PARAM_STR(span_id)
    Z_PARAM_OPTIONAL
    Z_PARAM_LONG(trace_flags)
    Z_PARAM_BOOL(is_remote)
    Z_PARAM_STR(trace_state)
    Z_PARAM_ARRAY(attributes)
    Z_PARAM_LONG(dropped_attributes)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    if (!rapira_readonly_str(obj, otel_link_props.trace_id, trace_id) ||
        !rapira_readonly_str(obj, otel_link_props.span_id, span_id) ||
        !rapira_readonly_long(obj, otel_link_props.trace_flags, trace_flags) ||
        !rapira_readonly_bool(obj, otel_link_props.is_remote, is_remote) ||
        !rapira_readonly_str_or_empty(obj, otel_link_props.trace_state,
                                      trace_state) ||
        !rapira_readonly_array_or_empty(obj, otel_link_props.attributes,
                                        attributes) ||
        !rapira_readonly_long(obj, otel_link_props.dropped_attributes,
                              dropped_attributes)) {
        RETURN_THROWS();
    }
}

ZEND_METHOD(Rapira_OpenTelemetry_Trace_Span, __construct) {
    zend_string *trace_id = NULL;
    zend_string *span_id = NULL;
    zend_string *parent_span_id = NULL;
    zend_string *name = NULL;
    zval *kind = NULL;
    zend_long start_time = 0;
    zend_long end_time = 0;
    zval *scope = NULL;
    zval *status = NULL;
    zval *attributes = NULL;
    zval *events = NULL;
    zval *links = NULL;
    bool parent_is_remote = false;
    zend_string *trace_state = NULL;
    zend_long dropped_attributes = 0;
    zend_long dropped_events = 0;
    zend_long dropped_links = 0;

    ZEND_PARSE_PARAMETERS_START(8, 17)
    Z_PARAM_STR(trace_id)
    Z_PARAM_STR(span_id)
    Z_PARAM_STR_OR_NULL(parent_span_id)
    Z_PARAM_STR(name)
    Z_PARAM_OBJECT_OF_CLASS(kind, rapira_ce_otel_span_kind)
    Z_PARAM_LONG(start_time)
    Z_PARAM_LONG(end_time)
    Z_PARAM_OBJECT_OF_CLASS(scope, rapira_ce_otel_scope)
    Z_PARAM_OPTIONAL
    Z_PARAM_OBJECT_OF_CLASS(status, rapira_ce_otel_status)
    Z_PARAM_ARRAY(attributes)
    Z_PARAM_ARRAY(events)
    Z_PARAM_ARRAY(links)
    Z_PARAM_BOOL(parent_is_remote)
    Z_PARAM_STR(trace_state)
    Z_PARAM_LONG(dropped_attributes)
    Z_PARAM_LONG(dropped_events)
    Z_PARAM_LONG(dropped_links)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    if (!rapira_readonly_str(obj, otel_span_props.trace_id, trace_id) ||
        !rapira_readonly_str(obj, otel_span_props.span_id, span_id) ||
        !rapira_readonly_str_or_null(obj, otel_span_props.parent_span_id,
                                     parent_span_id) ||
        !rapira_readonly_str(obj, otel_span_props.name, name) ||
        !rapira_readonly_zval(obj, otel_span_props.kind, kind) ||
        !rapira_readonly_long(obj, otel_span_props.start_time, start_time) ||
        !rapira_readonly_long(obj, otel_span_props.end_time, end_time) ||
        !rapira_readonly_zval(obj, otel_span_props.scope, scope)) {
        RETURN_THROWS();
    }

    zval *status_slot = rapira_readonly_slot(obj, otel_span_props.status);
    if (UNEXPECTED(status_slot == NULL)) {
        RETURN_THROWS();
    }
    if (status != NULL) {
        ZVAL_COPY(status_slot, status);
    } else {
        zval default_status;
        object_init_ex(&default_status, rapira_ce_otel_status);
        rapira_init_status(Z_OBJ(default_status), NULL, NULL);
        ZVAL_COPY_VALUE(status_slot, &default_status);
    }

    if (!rapira_readonly_array_or_empty(obj, otel_span_props.attributes,
                                        attributes) ||
        !rapira_readonly_array_or_empty(obj, otel_span_props.events, events) ||
        !rapira_readonly_array_or_empty(obj, otel_span_props.links, links) ||
        !rapira_readonly_bool(obj, otel_span_props.parent_is_remote,
                              parent_is_remote) ||
        !rapira_readonly_str_or_empty(obj, otel_span_props.trace_state,
                                      trace_state) ||
        !rapira_readonly_long(obj, otel_span_props.dropped_attributes,
                              dropped_attributes) ||
        !rapira_readonly_long(obj, otel_span_props.dropped_events,
                              dropped_events) ||
        !rapira_readonly_long(obj, otel_span_props.dropped_links,
                              dropped_links)) {
        RETURN_THROWS();
    }
}

ZEND_FUNCTION(Rapira_OpenTelemetry_export_span) {
    zval *span = NULL;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_OBJECT_OF_CLASS(span, rapira_ce_otel_span)
    ZEND_PARSE_PARAMETERS_END();

    rapira_rs_otel_export_span(Z_OBJ_P(span));
}

void rapira_register_otel_classes(void) {
    rapira_ce_otel_scope = register_class_Rapira_OpenTelemetry_Scope();
    otel_scope_props.name =
        rapira_prop_info(rapira_ce_otel_scope, ZEND_STRL("name"));
    otel_scope_props.version =
        rapira_prop_info(rapira_ce_otel_scope, ZEND_STRL("version"));
    otel_scope_props.schema_url =
        rapira_prop_info(rapira_ce_otel_scope, ZEND_STRL("schemaUrl"));
    otel_scope_props.attributes =
        rapira_prop_info(rapira_ce_otel_scope, ZEND_STRL("attributes"));

    rapira_ce_otel_span_kind =
        register_class_Rapira_OpenTelemetry_Trace_SpanKind();
    rapira_ce_otel_status_code =
        register_class_Rapira_OpenTelemetry_Trace_StatusCode();

    rapira_ce_otel_status = register_class_Rapira_OpenTelemetry_Trace_Status();
    otel_status_props.code =
        rapira_prop_info(rapira_ce_otel_status, ZEND_STRL("code"));
    otel_status_props.description =
        rapira_prop_info(rapira_ce_otel_status, ZEND_STRL("description"));

    rapira_ce_otel_event = register_class_Rapira_OpenTelemetry_Trace_Event();
    otel_event_props.name =
        rapira_prop_info(rapira_ce_otel_event, ZEND_STRL("name"));
    otel_event_props.time =
        rapira_prop_info(rapira_ce_otel_event, ZEND_STRL("time"));
    otel_event_props.attributes =
        rapira_prop_info(rapira_ce_otel_event, ZEND_STRL("attributes"));
    otel_event_props.dropped_attributes = rapira_prop_info(
        rapira_ce_otel_event, ZEND_STRL("droppedAttributesCount"));

    rapira_ce_otel_link = register_class_Rapira_OpenTelemetry_Trace_Link();
    otel_link_props.trace_id =
        rapira_prop_info(rapira_ce_otel_link, ZEND_STRL("traceId"));
    otel_link_props.span_id =
        rapira_prop_info(rapira_ce_otel_link, ZEND_STRL("spanId"));
    otel_link_props.trace_flags =
        rapira_prop_info(rapira_ce_otel_link, ZEND_STRL("traceFlags"));
    otel_link_props.is_remote =
        rapira_prop_info(rapira_ce_otel_link, ZEND_STRL("isRemote"));
    otel_link_props.trace_state =
        rapira_prop_info(rapira_ce_otel_link, ZEND_STRL("traceState"));
    otel_link_props.attributes =
        rapira_prop_info(rapira_ce_otel_link, ZEND_STRL("attributes"));
    otel_link_props.dropped_attributes = rapira_prop_info(
        rapira_ce_otel_link, ZEND_STRL("droppedAttributesCount"));

    rapira_ce_otel_span = register_class_Rapira_OpenTelemetry_Trace_Span();
    otel_span_props.trace_id =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("traceId"));
    otel_span_props.span_id =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("spanId"));
    otel_span_props.parent_span_id =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("parentSpanId"));
    otel_span_props.name =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("name"));
    otel_span_props.kind =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("kind"));
    otel_span_props.start_time =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("startTime"));
    otel_span_props.end_time =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("endTime"));
    otel_span_props.scope =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("scope"));
    otel_span_props.status =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("status"));
    otel_span_props.attributes =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("attributes"));
    otel_span_props.events =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("events"));
    otel_span_props.links =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("links"));
    otel_span_props.parent_is_remote =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("parentIsRemote"));
    otel_span_props.trace_state =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("traceState"));
    otel_span_props.dropped_attributes = rapira_prop_info(
        rapira_ce_otel_span, ZEND_STRL("droppedAttributesCount"));
    otel_span_props.dropped_events =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("droppedEventsCount"));
    otel_span_props.dropped_links =
        rapira_prop_info(rapira_ce_otel_span, ZEND_STRL("droppedLinksCount"));
}
