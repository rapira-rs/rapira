#include "rapira_grpc.h"
#include "ext/spl/spl_array.h"
#include <Zend/zend_generators.h>
#include <stdio.h>
#include <string.h>

// rust glue (src/php/call.rs); each returns false with a PHP exception pending
extern bool rapira_rs_grpc_services(zval *rv);
extern bool rapira_rs_grpc_message(const rapira_held *held, zval *memo);
extern bool rapira_rs_grpc_context(const rapira_held *held, zval *memo);
extern bool rapira_rs_grpc_respond(const rapira_held *held, const char *message,
                                   size_t len);
extern bool rapira_rs_grpc_fail(const rapira_held *held, zend_long code,
                                const zend_string *message, HashTable *details);
extern bool rapira_rs_grpc_add(const rapira_held *held, bool trailer,
                               bool binary, const char *name, size_t name_len,
                               const char *value, size_t value_len);
extern bool rapira_rs_grpc_snapshot(const rapira_held *held, bool trailer,
                                    zval *rv);
extern bool rapira_rs_grpc_stream_begin(const rapira_held *held);
// throws nothing; returns false when the host closed the call
extern bool rapira_rs_grpc_stream_send(const rapira_held *held,
                                       const char *message, size_t len);
// throws nothing
extern void rapira_rs_grpc_stream_end(const rapira_held *held);
extern void rapira_rs_grpc_stream_leave(const rapira_held *held);

// $entries is property slot 0 and the constructor always sets it.
static zend_always_inline zval *
rapira_grpc_metadata_entries(zend_object *metadata) {
    return OBJ_PROP_NUM(metadata, 0);
}

// client and bidi streaming stream the request; server and bidi streaming
// stream the response
static bool grpc_kind_streams(zval *this_ptr, bool request) {
    zend_string *kind = Z_STR_P(zend_enum_fetch_case_value(Z_OBJ_P(this_ptr)));
    if (zend_string_equals_literal(kind, "bidi-streaming")) {
        return true;
    }
    if (request) {
        return zend_string_equals_literal(kind, "client-streaming");
    }
    return zend_string_equals_literal(kind, "server-streaming");
}

ZEND_METHOD(Rapira_Grpc_MethodKind, isStreamingRequest) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_BOOL(grpc_kind_streams(ZEND_THIS, true));
}

ZEND_METHOD(Rapira_Grpc_MethodKind, isStreamingResponse) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_BOOL(grpc_kind_streams(ZEND_THIS, false));
}

ZEND_METHOD(Rapira_Grpc_ErrorDetail, __construct) {
    zend_string *type_url, *value;
    ZEND_PARSE_PARAMETERS_START(2, 2)
    Z_PARAM_STR(type_url)
    Z_PARAM_STR(value)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    zend_update_property_str(obj->ce, obj, ZEND_STRL("typeUrl"), type_url);
    zend_update_property_str(obj->ce, obj, ZEND_STRL("value"), value);
}

// writes the (StatusCode, message, details) triple to a Status object
static void grpc_status_props(zend_object *obj, zval *code,
                              zend_string *message, zval *details) {
    zend_class_entry *ce = obj->ce;
    zend_update_property(ce, obj, ZEND_STRL("code"), code);
    zend_update_property_str(ce, obj, ZEND_STRL("message"), message);
    zend_update_property(ce, obj, ZEND_STRL("details"), details);
}

// Writes message in the exception base scope, as Exception::__construct does.
// Writes the readonly status in the GrpcException scope, so a subclass in
// the app can call parent::__construct().
static void grpc_exception_props(zend_object *obj, zval *code,
                                 zend_string *message, zval *details) {
    zend_update_property_str(zend_get_exception_base(obj), obj,
                             ZEND_STRL("message"), message);
    zval status;
    object_init_ex(&status, rapira_ce_grpc_status);
    grpc_status_props(Z_OBJ(status), code, message, details);
    zend_update_property(rapira_ce_grpc_exception, obj, ZEND_STRL("status"),
                         &status);
    zval_ptr_dtor(&status);
}

// Status and GrpcException take the same (StatusCode, message, details) triple.
static void grpc_status_ctor(INTERNAL_FUNCTION_PARAMETERS,
                             void (*props)(zend_object *, zval *, zend_string *,
                                           zval *)) {
    zval *code;
    zend_string *message = ZSTR_EMPTY_ALLOC();
    zval empty;
    ZVAL_EMPTY_ARRAY(&empty);
    zval *details = &empty;
    ZEND_PARSE_PARAMETERS_START(1, 3)
    Z_PARAM_OBJECT_OF_CLASS(code, rapira_ce_grpc_status_code)
    Z_PARAM_OPTIONAL
    Z_PARAM_STR(message)
    Z_PARAM_ARRAY(details)
    ZEND_PARSE_PARAMETERS_END();

    props(Z_OBJ_P(ZEND_THIS), code, message, details);
}

ZEND_METHOD(Rapira_Grpc_Status, __construct) {
    grpc_status_ctor(INTERNAL_FUNCTION_PARAM_PASSTHRU, grpc_status_props);
}

// A PHP array key can contain NUL. Keep its full length in the exception.
static void grpc_metadata_type_error(const char *key, size_t len) {
    zend_string *message =
        zend_string_concat3(ZEND_STRL("metadata key "), key, len,
                            ZEND_STRL(" must map to a list of strings"));
    zend_throw_error_exception(zend_ce_type_error, message, 0, 0);
    zend_string_release(message);
}

static void grpc_metadata_value_error(const char *key, size_t len) {
    zend_string *message =
        zend_string_concat3(ZEND_STRL("a value of metadata key "), key, len,
                            ZEND_STRL(" is not printable ASCII"));
    zend_throw_error_exception(zend_ce_value_error, message, 0, 0);
    zend_string_release(message);
}

static bool grpc_metadata_key_valid(const char *key, size_t len) {
    if (len == 0) {
        return false;
    }
    for (size_t i = 0; i < len; i++) {
        unsigned char b = (unsigned char)key[i];
        if (b >= 0x80 || (b >= 'A' && b <= 'Z')) {
            return false;
        }
    }
    return true;
}

static bool grpc_metadata_printable(const char *val, size_t len) {
    for (size_t i = 0; i < len; i++) {
        unsigned char b = (unsigned char)val[i];
        if (b < 0x20 || b > 0x7e) {
            return false;
        }
    }
    return true;
}

// Throws and returns false on the first entry that breaks the Metadata rules.
static bool grpc_metadata_valid(HashTable *ht) {
    zend_ulong num_key;
    zend_string *str_key;
    zval *list;
    ZEND_HASH_FOREACH_KEY_VAL(ht, num_key, str_key, list) {
        char num_buf[32];
        const char *key;
        size_t key_len;
        if (str_key) {
            key = ZSTR_VAL(str_key);
            key_len = ZSTR_LEN(str_key);
        } else {
            int n = snprintf(num_buf, sizeof(num_buf), ZEND_LONG_FMT,
                             (zend_long)num_key);
            key = num_buf;
            key_len = (size_t)n;
        }
        if (!grpc_metadata_key_valid(key, key_len)) {
            zend_value_error(
                "a metadata key must be non-empty lower-case ASCII");
            return false;
        }
        ZVAL_DEREF(list);
        if (Z_TYPE_P(list) != IS_ARRAY ||
            !zend_array_is_list(Z_ARRVAL_P(list))) {
            grpc_metadata_type_error(key, key_len);
            return false;
        }
        bool binary = key_len >= 4 && memcmp(key + key_len - 4, "-bin", 4) == 0;
        zval *item;
        ZEND_HASH_FOREACH_VAL(Z_ARRVAL_P(list), item) {
            ZVAL_DEREF(item);
            if (Z_TYPE_P(item) != IS_STRING) {
                grpc_metadata_type_error(key, key_len);
                return false;
            }
            if (!binary &&
                !grpc_metadata_printable(Z_STRVAL_P(item), Z_STRLEN_P(item))) {
                grpc_metadata_value_error(key, key_len);
                return false;
            }
        }
        ZEND_HASH_FOREACH_END();
    }
    ZEND_HASH_FOREACH_END();
    return true;
}

ZEND_METHOD(Rapira_Grpc_Metadata, __construct) {
    zval empty;
    ZVAL_EMPTY_ARRAY(&empty);
    zval *entries = &empty;
    ZEND_PARSE_PARAMETERS_START(0, 1)
    Z_PARAM_OPTIONAL
    Z_PARAM_ARRAY(entries)
    ZEND_PARSE_PARAMETERS_END();

    if (!grpc_metadata_valid(Z_ARRVAL_P(entries))) {
        RETURN_THROWS();
    }
    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    zend_update_property(obj->ce, obj, ZEND_STRL("entries"), entries);
}

ZEND_METHOD(Rapira_Grpc_Metadata, values) {
    zend_string *name;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_STR(name)
    ZEND_PARSE_PARAMETERS_END();

    zval *entries = rapira_grpc_metadata_entries(Z_OBJ_P(ZEND_THIS));
    zend_string *key = zend_string_tolower(name);
    zval *found = zend_symtable_find(Z_ARRVAL_P(entries), key);
    zend_string_release(key);
    if (found) {
        RETURN_COPY_DEREF(found);
    }
    RETURN_EMPTY_ARRAY();
}

ZEND_METHOD(Rapira_Grpc_Metadata, count) {
    ZEND_PARSE_PARAMETERS_NONE();
    zval *entries = rapira_grpc_metadata_entries(Z_OBJ_P(ZEND_THIS));
    RETURN_LONG(zend_hash_num_elements(Z_ARRVAL_P(entries)));
}

ZEND_METHOD(Rapira_Grpc_Metadata, getIterator) {
    ZEND_PARSE_PARAMETERS_NONE();
    zval *entries = rapira_grpc_metadata_entries(Z_OBJ_P(ZEND_THIS));
    object_init_ex(return_value, spl_ce_ArrayIterator);
    zend_call_known_instance_method_with_1_params(
        spl_ce_ArrayIterator->constructor, Z_OBJ_P(return_value), NULL,
        entries);
}

ZEND_METHOD(Rapira_Grpc_MethodInfo, __construct) {
    zend_string *name, *input_type, *output_type;
    zval *kind;
    ZEND_PARSE_PARAMETERS_START(4, 4)
    Z_PARAM_STR(name)
    Z_PARAM_STR(input_type)
    Z_PARAM_STR(output_type)
    Z_PARAM_OBJECT_OF_CLASS(kind, rapira_ce_grpc_method_kind)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    zend_class_entry *ce = obj->ce;
    zend_update_property_str(ce, obj, ZEND_STRL("name"), name);
    zend_update_property_str(ce, obj, ZEND_STRL("inputType"), input_type);
    zend_update_property_str(ce, obj, ZEND_STRL("outputType"), output_type);
    zend_update_property(ce, obj, ZEND_STRL("kind"), kind);
}

ZEND_METHOD(Rapira_Grpc_ServiceInfo, __construct) {
    zend_string *name;
    zval *methods;
    ZEND_PARSE_PARAMETERS_START(2, 2)
    Z_PARAM_STR(name)
    Z_PARAM_ARRAY(methods)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    zend_update_property_str(obj->ce, obj, ZEND_STRL("name"), name);
    zend_update_property(obj->ce, obj, ZEND_STRL("methods"), methods);
}

ZEND_METHOD(Rapira_Grpc_Call_Context, __construct) {
    zend_string *method;
    zval *metadata, *remote, *tls, *protocol;
    double deadline, received_at;
    bool deadline_null;
    ZEND_PARSE_PARAMETERS_START(7, 7)
    Z_PARAM_STR(method)
    Z_PARAM_OBJECT_OF_CLASS(metadata, rapira_ce_grpc_metadata)
    Z_PARAM_DOUBLE_OR_NULL(deadline, deadline_null)
    Z_PARAM_ZVAL(remote)
    Z_PARAM_OBJECT_OF_CLASS_OR_NULL(tls, rapira_ce_tls)
    Z_PARAM_OBJECT_OF_CLASS(protocol, rapira_ce_grpc_protocol)
    Z_PARAM_DOUBLE(received_at)
    ZEND_PARSE_PARAMETERS_END();

    if (!rapira_address_arg(remote, 4)) {
        RETURN_THROWS();
    }
    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    zend_class_entry *ce = obj->ce;
    zend_update_property_str(ce, obj, ZEND_STRL("method"), method);
    zend_update_property(ce, obj, ZEND_STRL("metadata"), metadata);
    if (deadline_null) {
        zend_update_property_null(ce, obj, ZEND_STRL("deadline"));
    } else {
        zend_update_property_double(ce, obj, ZEND_STRL("deadline"), deadline);
    }
    zend_update_property(ce, obj, ZEND_STRL("remote"), remote);
    rapira_prop_obj_or_null(ce, obj, ZEND_STRL("tls"), tls);
    zend_update_property(ce, obj, ZEND_STRL("protocol"), protocol);
    zend_update_property_double(ce, obj, ZEND_STRL("receivedAt"), received_at);
}

ZEND_METHOD(Rapira_Grpc_Exception_GrpcException, __construct) {
    grpc_status_ctor(INTERNAL_FUNCTION_PARAM_PASSTHRU, grpc_exception_props);
}

ZEND_METHOD(Rapira_Internal_Grpc_Dispatcher, getServices) {
    ZEND_PARSE_PARAMETERS_NONE();
    RAPIRA_RETURN_THROWS_UNLESS(rapira_rs_grpc_services(return_value),
                                "getServices");
}

// getMessage() copies the message into memo slot 0 on its first call.
// Later calls return the same zend_string.
ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, getMessage) {
    ZEND_PARSE_PARAMETERS_NONE();
    rapira_unit_obj *call = rapira_unit_from(Z_OBJ_P(ZEND_THIS));
    if (Z_ISUNDEF(call->memos[0])) {
        RAPIRA_RETURN_THROWS_UNLESS(
            rapira_rs_grpc_message(&call->held, &call->memos[0]), "getMessage");
    }
    RETURN_COPY(&call->memos[0]);
}

ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, getContext) {
    ZEND_PARSE_PARAMETERS_NONE();
    rapira_unit_obj *call = rapira_unit_from(Z_OBJ_P(ZEND_THIS));
    if (Z_ISUNDEF(call->memos[1])) {
        RAPIRA_RETURN_THROWS_UNLESS(
            rapira_rs_grpc_context(&call->held, &call->memos[1]), "getContext");
    }
    RETURN_COPY(&call->memos[1]);
}

ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, getResponseMetadata) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_OBJ_COPY(Z_OBJ_P(ZEND_THIS));
}

ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, respond) {
    zend_string *message;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_STR(message)
    ZEND_PARSE_PARAMETERS_END();

    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_rs_grpc_respond(rapira_held_of(Z_OBJ_P(ZEND_THIS)),
                               ZSTR_VAL(message), ZSTR_LEN(message)),
        "respond");
}

// Sends one value that the generator of respond() yielded (argument 1).
static bool grpc_stream_send(const rapira_held *held, zval *value) {
    if (Z_TYPE_P(value) != IS_STRING) {
        zend_argument_type_error(1, "must yield strings, %s yielded",
                                 zend_zval_value_name(value));
        return false;
    }
    bool prev = rapira_timer_enter_rust();
    bool sent = rapira_rs_grpc_stream_send(held, ZSTR_VAL(Z_STR_P(value)),
                                           ZSTR_LEN(Z_STR_P(value)));
    rapira_timer_leave_rust(prev);
    return sent;
}

// Runs a generator to completion below this C frame so a PHP bailout crosses no
// Rust frame. Returns true when the generator ended with the call open.
static bool grpc_run_generator(zend_object *generator,
                               const rapira_held *held) {
    zend_generator *gen = (zend_generator *)generator;
    bool open = true;

    if (UNEXPECTED(!gen->execute_data)) {
        return true;
    }
    // Reject a generator already running on another fiber before reading a
    // stale yielded value from it.
    zend_generator *current = zend_generator_get_current(gen);
    if (UNEXPECTED(EG(exception))) {
        return false;
    }
    if (UNEXPECTED(current->flags & ZEND_GENERATOR_CURRENTLY_RUNNING)) {
        zend_throw_error(NULL, "Cannot resume an already running generator");
        return false;
    }

    // A generator that has not run advances to its first yield, as
    // zend_generator_ensure_initialized does:
    // https://github.com/php/php-src/blob/php-8.5.12/Zend/zend_generators.c#L908-L914
    if (Z_TYPE(gen->value) == IS_UNDEF && gen->execute_data &&
        gen->node.parent == NULL) {
        zend_generator_resume(gen);
        if (!EG(exception)) {
            gen->flags |= ZEND_GENERATOR_AT_FIRST_YIELD;
        }
    }
    while (!EG(exception) && gen->execute_data) {
        if (open) {
            // During a yield from, the current generator holds the value.
            current = zend_generator_get_current(gen);
            if (UNEXPECTED(EG(exception) || !gen->execute_data)) {
                break;
            }
            zval *value = &current->value;
            ZVAL_DEREF(value);
            if (grpc_stream_send(held, value)) {
                zend_generator_resume(gen);
                continue;
            }
            if (EG(exception)) {
                return false;
            }
            open = false;
        }
        zval discarded;
        object_init_ex(&discarded, rapira_ce_work_discarded_exception);
        zend_update_property_string(zend_get_exception_base(Z_OBJ(discarded)),
                                    Z_OBJ(discarded), ZEND_STRL("message"),
                                    "the host closed the call first");
        zend_call_method_with_1_params(generator, zend_ce_generator, NULL,
                                       "throw", NULL, &discarded);
        zval_ptr_dtor(&discarded);
    }
    if (EG(exception)) {
        return false;
    }
    return open;
}

// Sends each yielded string as one message.
ZEND_METHOD(Rapira_Internal_Grpc_ServerStreamingCall, respond) {
    zend_object *messages;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_OBJ_OF_CLASS(messages, zend_ce_generator)
    ZEND_PARSE_PARAMETERS_END();

    rapira_held *held = rapira_held_of(Z_OBJ_P(ZEND_THIS));
    // a call that the host closed does not start the generator
    RAPIRA_RETURN_THROWS_UNLESS(rapira_rs_grpc_stream_begin(held), "respond");
    // False needs no action. With an exception pending, a call that the host
    // did not close stays unfinalized, and fail() can end it. With none, the
    // host closed the call, so no outcome goes out.
    if (grpc_run_generator(messages, held)) {
        bool prev = rapira_timer_enter_rust();
        rapira_rs_grpc_stream_end(held);
        rapira_timer_leave_rust(prev);
    } else {
        rapira_rs_grpc_stream_leave(held);
    }
}

ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, fail) {
    zval *status;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_OBJECT_OF_CLASS(status, rapira_ce_grpc_status)
    ZEND_PARSE_PARAMETERS_END();

    // The constructor always sets $code, $message and $details in slots 0 to 2.
    zend_object *obj = Z_OBJ_P(status);
    zend_object *code = Z_OBJ_P(OBJ_PROP_NUM(obj, 0));
    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_rs_grpc_fail(rapira_held_of(Z_OBJ_P(ZEND_THIS)),
                            Z_LVAL_P(zend_enum_fetch_case_value(code)),
                            Z_STR_P(OBJ_PROP_NUM(obj, 1)),
                            Z_ARRVAL_P(OBJ_PROP_NUM(obj, 2))),
        "fail");
}

static void grpc_add(INTERNAL_FUNCTION_PARAMETERS, bool trailer, bool binary,
                     const char *what) {
    zend_string *name, *value;
    ZEND_PARSE_PARAMETERS_START(2, 2)
    Z_PARAM_STR(name)
    Z_PARAM_STR(value)
    ZEND_PARSE_PARAMETERS_END();

    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_rs_grpc_add(rapira_held_of(Z_OBJ_P(ZEND_THIS)), trailer, binary,
                           ZSTR_VAL(name), ZSTR_LEN(name), ZSTR_VAL(value),
                           ZSTR_LEN(value)),
        what);
}

ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, addHeader) {
    grpc_add(INTERNAL_FUNCTION_PARAM_PASSTHRU, false, false, "addHeader");
}

ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, addBinaryHeader) {
    grpc_add(INTERNAL_FUNCTION_PARAM_PASSTHRU, false, true, "addBinaryHeader");
}

ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, addTrailer) {
    grpc_add(INTERNAL_FUNCTION_PARAM_PASSTHRU, true, false, "addTrailer");
}

ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, addBinaryTrailer) {
    grpc_add(INTERNAL_FUNCTION_PARAM_PASSTHRU, true, true, "addBinaryTrailer");
}

static void grpc_snapshot(INTERNAL_FUNCTION_PARAMETERS, bool trailer,
                          const char *what) {
    ZEND_PARSE_PARAMETERS_NONE();
    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_rs_grpc_snapshot(rapira_held_of(Z_OBJ_P(ZEND_THIS)), trailer,
                                return_value),
        what);
}

ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, headers) {
    grpc_snapshot(INTERNAL_FUNCTION_PARAM_PASSTHRU, false, "headers");
}

ZEND_METHOD(Rapira_Internal_Grpc_UnaryCall, trailers) {
    grpc_snapshot(INTERNAL_FUNCTION_PARAM_PASSTHRU, true, "trailers");
}
