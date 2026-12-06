/* This is a generated file, edit rapira_otel.stub.php instead.
 * Stub hash: 6b706a58131dac93dfae158a0cca8010a999915b */

#include "zend_enum.h"

ZEND_BEGIN_ARG_INFO_EX(arginfo_class_Rapira_OpenTelemetry_Scope___construct, 0, 0, 1)
	ZEND_ARG_TYPE_INFO(0, name, IS_STRING, 0)
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, version, IS_STRING, 1, "null")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, schemaUrl, IS_STRING, 1, "null")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, attributes, IS_ARRAY, 0, "[]")
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_class_Rapira_OpenTelemetry_Trace_Status___construct, 0, 0, 0)
	ZEND_ARG_OBJ_INFO_WITH_DEFAULT_VALUE(0, code, Rapira\\OpenTelemetry\\Trace\\StatusCode, 0, "Rapira\\OpenTelemetry\\Trace\\StatusCode::Unset")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, description, IS_STRING, 0, "\'\'")
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_class_Rapira_OpenTelemetry_Trace_Event___construct, 0, 0, 2)
	ZEND_ARG_TYPE_INFO(0, name, IS_STRING, 0)
	ZEND_ARG_TYPE_INFO(0, time, IS_LONG, 0)
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, attributes, IS_ARRAY, 0, "[]")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, droppedAttributesCount, IS_LONG, 0, "0")
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_class_Rapira_OpenTelemetry_Trace_Link___construct, 0, 0, 2)
	ZEND_ARG_TYPE_INFO(0, traceId, IS_STRING, 0)
	ZEND_ARG_TYPE_INFO(0, spanId, IS_STRING, 0)
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, traceFlags, IS_LONG, 0, "0")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, isRemote, _IS_BOOL, 0, "false")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, traceState, IS_STRING, 0, "\'\'")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, attributes, IS_ARRAY, 0, "[]")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, droppedAttributesCount, IS_LONG, 0, "0")
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_class_Rapira_OpenTelemetry_Trace_Span___construct, 0, 0, 8)
	ZEND_ARG_TYPE_INFO(0, traceId, IS_STRING, 0)
	ZEND_ARG_TYPE_INFO(0, spanId, IS_STRING, 0)
	ZEND_ARG_TYPE_INFO(0, parentSpanId, IS_STRING, 1)
	ZEND_ARG_TYPE_INFO(0, name, IS_STRING, 0)
	ZEND_ARG_OBJ_INFO(0, kind, Rapira\\OpenTelemetry\\Trace\\SpanKind, 0)
	ZEND_ARG_TYPE_INFO(0, startTime, IS_LONG, 0)
	ZEND_ARG_TYPE_INFO(0, endTime, IS_LONG, 0)
	ZEND_ARG_OBJ_INFO(0, scope, Rapira\\OpenTelemetry\\Scope, 0)
	ZEND_ARG_OBJ_INFO_WITH_DEFAULT_VALUE(0, status, Rapira\\OpenTelemetry\\Trace\\Status, 0, "new Rapira\\OpenTelemetry\\Trace\\Status()")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, attributes, IS_ARRAY, 0, "[]")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, events, IS_ARRAY, 0, "[]")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, links, IS_ARRAY, 0, "[]")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, parentIsRemote, _IS_BOOL, 0, "false")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, traceState, IS_STRING, 0, "\'\'")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, droppedAttributesCount, IS_LONG, 0, "0")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, droppedEventsCount, IS_LONG, 0, "0")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, droppedLinksCount, IS_LONG, 0, "0")
ZEND_END_ARG_INFO()

ZEND_METHOD(Rapira_OpenTelemetry_Scope, __construct);
ZEND_METHOD(Rapira_OpenTelemetry_Trace_Status, __construct);
ZEND_METHOD(Rapira_OpenTelemetry_Trace_Event, __construct);
ZEND_METHOD(Rapira_OpenTelemetry_Trace_Link, __construct);
ZEND_METHOD(Rapira_OpenTelemetry_Trace_Span, __construct);

static const zend_function_entry class_Rapira_OpenTelemetry_Scope_methods[] = {
	ZEND_ME(Rapira_OpenTelemetry_Scope, __construct, arginfo_class_Rapira_OpenTelemetry_Scope___construct, ZEND_ACC_PUBLIC)
	ZEND_FE_END
};

static const zend_function_entry class_Rapira_OpenTelemetry_Trace_Status_methods[] = {
	ZEND_ME(Rapira_OpenTelemetry_Trace_Status, __construct, arginfo_class_Rapira_OpenTelemetry_Trace_Status___construct, ZEND_ACC_PUBLIC)
	ZEND_FE_END
};

static const zend_function_entry class_Rapira_OpenTelemetry_Trace_Event_methods[] = {
	ZEND_ME(Rapira_OpenTelemetry_Trace_Event, __construct, arginfo_class_Rapira_OpenTelemetry_Trace_Event___construct, ZEND_ACC_PUBLIC)
	ZEND_FE_END
};

static const zend_function_entry class_Rapira_OpenTelemetry_Trace_Link_methods[] = {
	ZEND_ME(Rapira_OpenTelemetry_Trace_Link, __construct, arginfo_class_Rapira_OpenTelemetry_Trace_Link___construct, ZEND_ACC_PUBLIC)
	ZEND_FE_END
};

static const zend_function_entry class_Rapira_OpenTelemetry_Trace_Span_methods[] = {
	ZEND_ME(Rapira_OpenTelemetry_Trace_Span, __construct, arginfo_class_Rapira_OpenTelemetry_Trace_Span___construct, ZEND_ACC_PUBLIC)
	ZEND_FE_END
};

static zend_class_entry *register_class_Rapira_OpenTelemetry_Scope(void)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\OpenTelemetry", "Scope", class_Rapira_OpenTelemetry_Scope_methods);
	class_entry = zend_register_internal_class_with_flags(&ce, NULL, ZEND_ACC_FINAL|ZEND_ACC_NO_DYNAMIC_PROPERTIES|ZEND_ACC_NOT_SERIALIZABLE|ZEND_ACC_READONLY_CLASS);

	zval property_name_default_value;
	ZVAL_UNDEF(&property_name_default_value);
	zend_declare_typed_property(class_entry, ZSTR_KNOWN(ZEND_STR_NAME), &property_name_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));

	zval property_version_default_value;
	ZVAL_UNDEF(&property_version_default_value);
	zend_string *property_version_name = zend_string_init("version", sizeof("version") - 1, true);
	zend_declare_typed_property(class_entry, property_version_name, &property_version_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING|MAY_BE_NULL));
	zend_string_release_ex(property_version_name, true);

	zval property_schemaUrl_default_value;
	ZVAL_UNDEF(&property_schemaUrl_default_value);
	zend_string *property_schemaUrl_name = zend_string_init("schemaUrl", sizeof("schemaUrl") - 1, true);
	zend_declare_typed_property(class_entry, property_schemaUrl_name, &property_schemaUrl_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING|MAY_BE_NULL));
	zend_string_release_ex(property_schemaUrl_name, true);

	zval property_attributes_default_value;
	ZVAL_UNDEF(&property_attributes_default_value);
	zend_string *property_attributes_name = zend_string_init("attributes", sizeof("attributes") - 1, true);
	zend_declare_typed_property(class_entry, property_attributes_name, &property_attributes_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_ARRAY));
	zend_string_release_ex(property_attributes_name, true);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_OpenTelemetry_Trace_SpanKind(void)
{
	zend_class_entry *class_entry = zend_register_internal_enum("Rapira\\OpenTelemetry\\Trace\\SpanKind", IS_UNDEF, NULL);

	zend_enum_add_case_cstr(class_entry, "Internal", NULL);

	zend_enum_add_case_cstr(class_entry, "Server", NULL);

	zend_enum_add_case_cstr(class_entry, "Client", NULL);

	zend_enum_add_case_cstr(class_entry, "Producer", NULL);

	zend_enum_add_case_cstr(class_entry, "Consumer", NULL);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_OpenTelemetry_Trace_StatusCode(void)
{
	zend_class_entry *class_entry = zend_register_internal_enum("Rapira\\OpenTelemetry\\Trace\\StatusCode", IS_UNDEF, NULL);

	zend_enum_add_case_cstr(class_entry, "Unset", NULL);

	zend_enum_add_case_cstr(class_entry, "Ok", NULL);

	zend_enum_add_case_cstr(class_entry, "Error", NULL);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_OpenTelemetry_Trace_Status(void)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\OpenTelemetry\\Trace", "Status", class_Rapira_OpenTelemetry_Trace_Status_methods);
	class_entry = zend_register_internal_class_with_flags(&ce, NULL, ZEND_ACC_FINAL|ZEND_ACC_NO_DYNAMIC_PROPERTIES|ZEND_ACC_NOT_SERIALIZABLE|ZEND_ACC_READONLY_CLASS);

	zval property_code_default_value;
	ZVAL_UNDEF(&property_code_default_value);
	zend_string *property_code_class_Rapira_OpenTelemetry_Trace_StatusCode = zend_string_init("Rapira\\OpenTelemetry\\Trace\\StatusCode", sizeof("Rapira\\OpenTelemetry\\Trace\\StatusCode")-1, 1);
	zend_declare_typed_property(class_entry, ZSTR_KNOWN(ZEND_STR_CODE), &property_code_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_CLASS(property_code_class_Rapira_OpenTelemetry_Trace_StatusCode, 0, 0));

	zval property_description_default_value;
	ZVAL_UNDEF(&property_description_default_value);
	zend_string *property_description_name = zend_string_init("description", sizeof("description") - 1, true);
	zend_declare_typed_property(class_entry, property_description_name, &property_description_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));
	zend_string_release_ex(property_description_name, true);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_OpenTelemetry_Trace_Event(void)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\OpenTelemetry\\Trace", "Event", class_Rapira_OpenTelemetry_Trace_Event_methods);
	class_entry = zend_register_internal_class_with_flags(&ce, NULL, ZEND_ACC_FINAL|ZEND_ACC_NO_DYNAMIC_PROPERTIES|ZEND_ACC_NOT_SERIALIZABLE|ZEND_ACC_READONLY_CLASS);

	zval property_name_default_value;
	ZVAL_UNDEF(&property_name_default_value);
	zend_declare_typed_property(class_entry, ZSTR_KNOWN(ZEND_STR_NAME), &property_name_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));

	zval property_time_default_value;
	ZVAL_UNDEF(&property_time_default_value);
	zend_string *property_time_name = zend_string_init("time", sizeof("time") - 1, true);
	zend_declare_typed_property(class_entry, property_time_name, &property_time_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_LONG));
	zend_string_release_ex(property_time_name, true);

	zval property_attributes_default_value;
	ZVAL_UNDEF(&property_attributes_default_value);
	zend_string *property_attributes_name = zend_string_init("attributes", sizeof("attributes") - 1, true);
	zend_declare_typed_property(class_entry, property_attributes_name, &property_attributes_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_ARRAY));
	zend_string_release_ex(property_attributes_name, true);

	zval property_droppedAttributesCount_default_value;
	ZVAL_UNDEF(&property_droppedAttributesCount_default_value);
	zend_string *property_droppedAttributesCount_name = zend_string_init("droppedAttributesCount", sizeof("droppedAttributesCount") - 1, true);
	zend_declare_typed_property(class_entry, property_droppedAttributesCount_name, &property_droppedAttributesCount_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_LONG));
	zend_string_release_ex(property_droppedAttributesCount_name, true);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_OpenTelemetry_Trace_Link(void)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\OpenTelemetry\\Trace", "Link", class_Rapira_OpenTelemetry_Trace_Link_methods);
	class_entry = zend_register_internal_class_with_flags(&ce, NULL, ZEND_ACC_FINAL|ZEND_ACC_NO_DYNAMIC_PROPERTIES|ZEND_ACC_NOT_SERIALIZABLE|ZEND_ACC_READONLY_CLASS);

	zval property_traceId_default_value;
	ZVAL_UNDEF(&property_traceId_default_value);
	zend_string *property_traceId_name = zend_string_init("traceId", sizeof("traceId") - 1, true);
	zend_declare_typed_property(class_entry, property_traceId_name, &property_traceId_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));
	zend_string_release_ex(property_traceId_name, true);

	zval property_spanId_default_value;
	ZVAL_UNDEF(&property_spanId_default_value);
	zend_string *property_spanId_name = zend_string_init("spanId", sizeof("spanId") - 1, true);
	zend_declare_typed_property(class_entry, property_spanId_name, &property_spanId_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));
	zend_string_release_ex(property_spanId_name, true);

	zval property_traceFlags_default_value;
	ZVAL_UNDEF(&property_traceFlags_default_value);
	zend_string *property_traceFlags_name = zend_string_init("traceFlags", sizeof("traceFlags") - 1, true);
	zend_declare_typed_property(class_entry, property_traceFlags_name, &property_traceFlags_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_LONG));
	zend_string_release_ex(property_traceFlags_name, true);

	zval property_isRemote_default_value;
	ZVAL_UNDEF(&property_isRemote_default_value);
	zend_string *property_isRemote_name = zend_string_init("isRemote", sizeof("isRemote") - 1, true);
	zend_declare_typed_property(class_entry, property_isRemote_name, &property_isRemote_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_BOOL));
	zend_string_release_ex(property_isRemote_name, true);

	zval property_traceState_default_value;
	ZVAL_UNDEF(&property_traceState_default_value);
	zend_string *property_traceState_name = zend_string_init("traceState", sizeof("traceState") - 1, true);
	zend_declare_typed_property(class_entry, property_traceState_name, &property_traceState_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));
	zend_string_release_ex(property_traceState_name, true);

	zval property_attributes_default_value;
	ZVAL_UNDEF(&property_attributes_default_value);
	zend_string *property_attributes_name = zend_string_init("attributes", sizeof("attributes") - 1, true);
	zend_declare_typed_property(class_entry, property_attributes_name, &property_attributes_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_ARRAY));
	zend_string_release_ex(property_attributes_name, true);

	zval property_droppedAttributesCount_default_value;
	ZVAL_UNDEF(&property_droppedAttributesCount_default_value);
	zend_string *property_droppedAttributesCount_name = zend_string_init("droppedAttributesCount", sizeof("droppedAttributesCount") - 1, true);
	zend_declare_typed_property(class_entry, property_droppedAttributesCount_name, &property_droppedAttributesCount_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_LONG));
	zend_string_release_ex(property_droppedAttributesCount_name, true);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_OpenTelemetry_Trace_Span(void)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\OpenTelemetry\\Trace", "Span", class_Rapira_OpenTelemetry_Trace_Span_methods);
	class_entry = zend_register_internal_class_with_flags(&ce, NULL, ZEND_ACC_FINAL|ZEND_ACC_NO_DYNAMIC_PROPERTIES|ZEND_ACC_NOT_SERIALIZABLE|ZEND_ACC_READONLY_CLASS);

	zval property_traceId_default_value;
	ZVAL_UNDEF(&property_traceId_default_value);
	zend_string *property_traceId_name = zend_string_init("traceId", sizeof("traceId") - 1, true);
	zend_declare_typed_property(class_entry, property_traceId_name, &property_traceId_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));
	zend_string_release_ex(property_traceId_name, true);

	zval property_spanId_default_value;
	ZVAL_UNDEF(&property_spanId_default_value);
	zend_string *property_spanId_name = zend_string_init("spanId", sizeof("spanId") - 1, true);
	zend_declare_typed_property(class_entry, property_spanId_name, &property_spanId_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));
	zend_string_release_ex(property_spanId_name, true);

	zval property_parentSpanId_default_value;
	ZVAL_UNDEF(&property_parentSpanId_default_value);
	zend_string *property_parentSpanId_name = zend_string_init("parentSpanId", sizeof("parentSpanId") - 1, true);
	zend_declare_typed_property(class_entry, property_parentSpanId_name, &property_parentSpanId_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING|MAY_BE_NULL));
	zend_string_release_ex(property_parentSpanId_name, true);

	zval property_name_default_value;
	ZVAL_UNDEF(&property_name_default_value);
	zend_declare_typed_property(class_entry, ZSTR_KNOWN(ZEND_STR_NAME), &property_name_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));

	zval property_kind_default_value;
	ZVAL_UNDEF(&property_kind_default_value);
	zend_string *property_kind_name = zend_string_init("kind", sizeof("kind") - 1, true);
	zend_string *property_kind_class_Rapira_OpenTelemetry_Trace_SpanKind = zend_string_init("Rapira\\OpenTelemetry\\Trace\\SpanKind", sizeof("Rapira\\OpenTelemetry\\Trace\\SpanKind")-1, 1);
	zend_declare_typed_property(class_entry, property_kind_name, &property_kind_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_CLASS(property_kind_class_Rapira_OpenTelemetry_Trace_SpanKind, 0, 0));
	zend_string_release_ex(property_kind_name, true);

	zval property_startTime_default_value;
	ZVAL_UNDEF(&property_startTime_default_value);
	zend_string *property_startTime_name = zend_string_init("startTime", sizeof("startTime") - 1, true);
	zend_declare_typed_property(class_entry, property_startTime_name, &property_startTime_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_LONG));
	zend_string_release_ex(property_startTime_name, true);

	zval property_endTime_default_value;
	ZVAL_UNDEF(&property_endTime_default_value);
	zend_string *property_endTime_name = zend_string_init("endTime", sizeof("endTime") - 1, true);
	zend_declare_typed_property(class_entry, property_endTime_name, &property_endTime_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_LONG));
	zend_string_release_ex(property_endTime_name, true);

	zval property_scope_default_value;
	ZVAL_UNDEF(&property_scope_default_value);
	zend_string *property_scope_name = zend_string_init("scope", sizeof("scope") - 1, true);
	zend_string *property_scope_class_Rapira_OpenTelemetry_Scope = zend_string_init("Rapira\\OpenTelemetry\\Scope", sizeof("Rapira\\OpenTelemetry\\Scope")-1, 1);
	zend_declare_typed_property(class_entry, property_scope_name, &property_scope_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_CLASS(property_scope_class_Rapira_OpenTelemetry_Scope, 0, 0));
	zend_string_release_ex(property_scope_name, true);

	zval property_status_default_value;
	ZVAL_UNDEF(&property_status_default_value);
	zend_string *property_status_name = zend_string_init("status", sizeof("status") - 1, true);
	zend_string *property_status_class_Rapira_OpenTelemetry_Trace_Status = zend_string_init("Rapira\\OpenTelemetry\\Trace\\Status", sizeof("Rapira\\OpenTelemetry\\Trace\\Status")-1, 1);
	zend_declare_typed_property(class_entry, property_status_name, &property_status_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_CLASS(property_status_class_Rapira_OpenTelemetry_Trace_Status, 0, 0));
	zend_string_release_ex(property_status_name, true);

	zval property_attributes_default_value;
	ZVAL_UNDEF(&property_attributes_default_value);
	zend_string *property_attributes_name = zend_string_init("attributes", sizeof("attributes") - 1, true);
	zend_declare_typed_property(class_entry, property_attributes_name, &property_attributes_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_ARRAY));
	zend_string_release_ex(property_attributes_name, true);

	zval property_events_default_value;
	ZVAL_UNDEF(&property_events_default_value);
	zend_string *property_events_name = zend_string_init("events", sizeof("events") - 1, true);
	zend_declare_typed_property(class_entry, property_events_name, &property_events_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_ARRAY));
	zend_string_release_ex(property_events_name, true);

	zval property_links_default_value;
	ZVAL_UNDEF(&property_links_default_value);
	zend_string *property_links_name = zend_string_init("links", sizeof("links") - 1, true);
	zend_declare_typed_property(class_entry, property_links_name, &property_links_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_ARRAY));
	zend_string_release_ex(property_links_name, true);

	zval property_parentIsRemote_default_value;
	ZVAL_UNDEF(&property_parentIsRemote_default_value);
	zend_string *property_parentIsRemote_name = zend_string_init("parentIsRemote", sizeof("parentIsRemote") - 1, true);
	zend_declare_typed_property(class_entry, property_parentIsRemote_name, &property_parentIsRemote_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_BOOL));
	zend_string_release_ex(property_parentIsRemote_name, true);

	zval property_traceState_default_value;
	ZVAL_UNDEF(&property_traceState_default_value);
	zend_string *property_traceState_name = zend_string_init("traceState", sizeof("traceState") - 1, true);
	zend_declare_typed_property(class_entry, property_traceState_name, &property_traceState_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));
	zend_string_release_ex(property_traceState_name, true);

	zval property_droppedAttributesCount_default_value;
	ZVAL_UNDEF(&property_droppedAttributesCount_default_value);
	zend_string *property_droppedAttributesCount_name = zend_string_init("droppedAttributesCount", sizeof("droppedAttributesCount") - 1, true);
	zend_declare_typed_property(class_entry, property_droppedAttributesCount_name, &property_droppedAttributesCount_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_LONG));
	zend_string_release_ex(property_droppedAttributesCount_name, true);

	zval property_droppedEventsCount_default_value;
	ZVAL_UNDEF(&property_droppedEventsCount_default_value);
	zend_string *property_droppedEventsCount_name = zend_string_init("droppedEventsCount", sizeof("droppedEventsCount") - 1, true);
	zend_declare_typed_property(class_entry, property_droppedEventsCount_name, &property_droppedEventsCount_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_LONG));
	zend_string_release_ex(property_droppedEventsCount_name, true);

	zval property_droppedLinksCount_default_value;
	ZVAL_UNDEF(&property_droppedLinksCount_default_value);
	zend_string *property_droppedLinksCount_name = zend_string_init("droppedLinksCount", sizeof("droppedLinksCount") - 1, true);
	zend_declare_typed_property(class_entry, property_droppedLinksCount_name, &property_droppedLinksCount_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_LONG));
	zend_string_release_ex(property_droppedLinksCount_name, true);

	return class_entry;
}
