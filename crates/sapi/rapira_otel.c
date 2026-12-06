#include "rapira_sapi.h"

#include "rapira_otel_arginfo.h"

zend_class_entry *rapira_ce_otel_scope;
zend_class_entry *rapira_ce_otel_span_kind;
zend_class_entry *rapira_ce_otel_status_code;
zend_class_entry *rapira_ce_otel_status;
zend_class_entry *rapira_ce_otel_event;
zend_class_entry *rapira_ce_otel_link;
zend_class_entry *rapira_ce_otel_span;

static zend_always_inline void
rapira_prop_array_or_empty(zend_class_entry *ce, zend_object *obj,
                           const char *name, size_t name_len, zval *value) {
    if (value) {
        zend_update_property(ce, obj, name, name_len, value);
    } else {
        zval empty;
        ZVAL_EMPTY_ARRAY(&empty);
        zend_update_property(ce, obj, name, name_len, &empty);
    }
}

static zend_always_inline void rapira_prop_str_or_empty(zend_class_entry *ce,
                                                        zend_object *obj,
                                                        const char *name,
                                                        size_t name_len,
                                                        zend_string *value) {
    zend_update_property_str(ce, obj, name, name_len,
                             value ? value : ZSTR_EMPTY_ALLOC());
}

static void rapira_init_status(zend_object *obj, zval *code,
                               zend_string *description) {
    zval default_code;
    if (!code) {
        rapira_zval_enum_case(&default_code, rapira_ce_otel_status_code,
                              "Unset");
        code = &default_code;
    }
    zend_update_property(rapira_ce_otel_status, obj, ZEND_STRL("code"), code);
    if (code == &default_code) {
        zval_ptr_dtor(&default_code);
    }
    rapira_prop_str_or_empty(rapira_ce_otel_status, obj,
                             ZEND_STRL("description"), description);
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

    zend_class_entry *ce = rapira_ce_otel_scope;
    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    zend_update_property_str(ce, obj, ZEND_STRL("name"), name);
    rapira_prop_str_or_null(ce, obj, ZEND_STRL("version"), version);
    rapira_prop_str_or_null(ce, obj, ZEND_STRL("schemaUrl"), schema_url);
    rapira_prop_array_or_empty(ce, obj, ZEND_STRL("attributes"), attributes);
}

ZEND_METHOD(Rapira_OpenTelemetry_Trace_Status, __construct) {
    zval *code = NULL;
    zend_string *description = NULL;

    ZEND_PARSE_PARAMETERS_START(0, 2)
    Z_PARAM_OPTIONAL
    Z_PARAM_OBJECT_OF_CLASS(code, rapira_ce_otel_status_code)
    Z_PARAM_STR(description)
    ZEND_PARSE_PARAMETERS_END();

    rapira_init_status(Z_OBJ_P(ZEND_THIS), code, description);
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

    zend_class_entry *ce = rapira_ce_otel_event;
    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    zend_update_property_str(ce, obj, ZEND_STRL("name"), name);
    zend_update_property_long(ce, obj, ZEND_STRL("time"), time);
    rapira_prop_array_or_empty(ce, obj, ZEND_STRL("attributes"), attributes);
    zend_update_property_long(ce, obj, ZEND_STRL("droppedAttributesCount"),
                              dropped_attributes);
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

    zend_class_entry *ce = rapira_ce_otel_link;
    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    zend_update_property_str(ce, obj, ZEND_STRL("traceId"), trace_id);
    zend_update_property_str(ce, obj, ZEND_STRL("spanId"), span_id);
    zend_update_property_long(ce, obj, ZEND_STRL("traceFlags"), trace_flags);
    zend_update_property_bool(ce, obj, ZEND_STRL("isRemote"), is_remote);
    rapira_prop_str_or_empty(ce, obj, ZEND_STRL("traceState"), trace_state);
    rapira_prop_array_or_empty(ce, obj, ZEND_STRL("attributes"), attributes);
    zend_update_property_long(ce, obj, ZEND_STRL("droppedAttributesCount"),
                              dropped_attributes);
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

    zend_class_entry *ce = rapira_ce_otel_span;
    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    zend_update_property_str(ce, obj, ZEND_STRL("traceId"), trace_id);
    zend_update_property_str(ce, obj, ZEND_STRL("spanId"), span_id);
    rapira_prop_str_or_null(ce, obj, ZEND_STRL("parentSpanId"), parent_span_id);
    zend_update_property_str(ce, obj, ZEND_STRL("name"), name);
    zend_update_property(ce, obj, ZEND_STRL("kind"), kind);
    zend_update_property_long(ce, obj, ZEND_STRL("startTime"), start_time);
    zend_update_property_long(ce, obj, ZEND_STRL("endTime"), end_time);
    zend_update_property(ce, obj, ZEND_STRL("scope"), scope);

    zval default_status;
    if (!status) {
        object_init_ex(&default_status, rapira_ce_otel_status);
        rapira_init_status(Z_OBJ_P(&default_status), NULL, NULL);
        status = &default_status;
    }
    zend_update_property(ce, obj, ZEND_STRL("status"), status);
    if (status == &default_status) {
        zval_ptr_dtor(&default_status);
    }

    rapira_prop_array_or_empty(ce, obj, ZEND_STRL("attributes"), attributes);
    rapira_prop_array_or_empty(ce, obj, ZEND_STRL("events"), events);
    rapira_prop_array_or_empty(ce, obj, ZEND_STRL("links"), links);
    zend_update_property_bool(ce, obj, ZEND_STRL("parentIsRemote"),
                              parent_is_remote);
    rapira_prop_str_or_empty(ce, obj, ZEND_STRL("traceState"), trace_state);
    zend_update_property_long(ce, obj, ZEND_STRL("droppedAttributesCount"),
                              dropped_attributes);
    zend_update_property_long(ce, obj, ZEND_STRL("droppedEventsCount"),
                              dropped_events);
    zend_update_property_long(ce, obj, ZEND_STRL("droppedLinksCount"),
                              dropped_links);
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
    rapira_ce_otel_span_kind =
        register_class_Rapira_OpenTelemetry_Trace_SpanKind();
    rapira_ce_otel_status_code =
        register_class_Rapira_OpenTelemetry_Trace_StatusCode();
    rapira_ce_otel_status = register_class_Rapira_OpenTelemetry_Trace_Status();
    rapira_ce_otel_event = register_class_Rapira_OpenTelemetry_Trace_Event();
    rapira_ce_otel_link = register_class_Rapira_OpenTelemetry_Trace_Link();
    rapira_ce_otel_span = register_class_Rapira_OpenTelemetry_Trace_Span();
}
