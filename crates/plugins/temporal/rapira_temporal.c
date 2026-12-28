#include "../../sapi/rapira_sapi.h"
#include "rapira_temporal_arginfo.h"

typedef struct {
    void *ptr;
    zend_object std;
} temporal_obj;

static inline temporal_obj *temporal_obj_from(zend_object *std) {
    return (temporal_obj *)((char *)std - offsetof(temporal_obj, std));
}

void rapira_temporal_register_classes(void);
void rapira_temporal_rshutdown(void);
void rapira_temporal_forget(void);

extern void *rapira_temporal_rs_runtime_default(char *err_buf, size_t err_cap);
extern void *rapira_temporal_rs_runtime_create(char *err_buf, size_t err_cap);
extern bool rapira_temporal_rs_runtime_is_shutdown_requested(void);
extern void rapira_temporal_rs_runtime_drop(void *ptr);

static zend_class_entry *temporal_ce_bridge_exception;
static zend_class_entry *temporal_ce_rpc_exception;
static zend_class_entry *temporal_ce_runtime;

static zend_object_handlers temporal_runtime_handlers;

// Per-cycle memoized default Runtime. RSHUTDOWN releases it.
ZEND_TLS zval rapira_temporal_runtime_memo;

static void temporal_throw_bridge_error(const char *err, const char *fallback) {
    if (err[0] != '\0') {
        zend_throw_exception(temporal_ce_bridge_exception, err, 0);
        return;
    }
    zend_throw_error(NULL, "%s failed", fallback);
}

static void temporal_runtime_free(zend_object *std) {
    temporal_obj *obj = temporal_obj_from(std);
    void *ptr = obj->ptr;
    obj->ptr = NULL;
    if (ptr != NULL) {
        rapira_temporal_rs_runtime_drop(ptr);
    }
    zend_object_std_dtor(std);
}

// Allocate the PHP object before calling Rust so a Zend OOM bailout never
// leaks an unattached native handle.
static bool temporal_runtime_init(zval *dst, void *(*init_fn)(char *, size_t),
                                  const char *fallback) {
    object_init_ex(dst, temporal_ce_runtime);

    char err[512];
    err[0] = '\0';
    void *ptr = init_fn(err, sizeof(err));
    if (ptr == NULL) {
        zval_ptr_dtor(dst);
        ZVAL_UNDEF(dst);
        temporal_throw_bridge_error(err, fallback);
        return false;
    }
    temporal_obj_from(Z_OBJ_P(dst))->ptr = ptr;
    return true;
}

ZEND_METHOD(Temporal_Internal_Bridge_RpcException, __construct) {
    zend_long grpc_code;
    zend_string *message = NULL;
    zend_string *details = NULL;
    zval *previous = NULL;

    ZEND_PARSE_PARAMETERS_START(1, 4)
    Z_PARAM_LONG(grpc_code)
    Z_PARAM_OPTIONAL
    Z_PARAM_STR(message)
    Z_PARAM_STR(details)
    Z_PARAM_OBJECT_OF_CLASS_OR_NULL(previous, zend_ce_throwable)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    // Write readonly properties before delegating to Exception::__construct so
    // re-invoking __construct() fails cleanly without mutating base state.
    zend_update_property_long(temporal_ce_rpc_exception, obj,
                              ZEND_STRL("grpcCode"), grpc_code);
    if (EG(exception)) {
        RETURN_THROWS();
    }
    zend_update_property_str(temporal_ce_rpc_exception, obj,
                             ZEND_STRL("detailsBytes"),
                             details != NULL ? details : ZSTR_EMPTY_ALLOC());
    if (EG(exception)) {
        RETURN_THROWS();
    }

    zval args[3];
    if (message != NULL) {
        ZVAL_STR_COPY(&args[0], message);
    } else {
        ZVAL_EMPTY_STRING(&args[0]);
    }
    ZVAL_LONG(&args[1], grpc_code);
    if (previous != NULL) {
        ZVAL_COPY(&args[2], previous);
    } else {
        ZVAL_NULL(&args[2]);
    }

    zend_call_known_instance_method(zend_ce_exception->constructor, obj, NULL,
                                    3, args);
    zval_ptr_dtor(&args[0]);
    zval_ptr_dtor(&args[2]);
    if (EG(exception)) {
        RETURN_THROWS();
    }
}

ZEND_METHOD(Temporal_Internal_Bridge_Runtime, default) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (Z_ISUNDEF(rapira_temporal_runtime_memo)) {
        if (!temporal_runtime_init(&rapira_temporal_runtime_memo,
                                   rapira_temporal_rs_runtime_default,
                                   "Temporal Runtime::default")) {
            RETURN_THROWS();
        }
    }
    RETURN_COPY(&rapira_temporal_runtime_memo);
}

ZEND_METHOD(Temporal_Internal_Bridge_Runtime, create) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!temporal_runtime_init(return_value, rapira_temporal_rs_runtime_create,
                               "Temporal Runtime::create")) {
        RETURN_THROWS();
    }
}

ZEND_METHOD(Temporal_Internal_Bridge_Runtime, isShutdownRequested) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_BOOL(rapira_temporal_rs_runtime_is_shutdown_requested());
}

void rapira_temporal_rshutdown(void) {
    zval_ptr_dtor(&rapira_temporal_runtime_memo);
    ZVAL_UNDEF(&rapira_temporal_runtime_memo);
}

void rapira_temporal_forget(void) { ZVAL_UNDEF(&rapira_temporal_runtime_memo); }

void rapira_temporal_register_classes(void) {
    temporal_ce_bridge_exception =
        register_class_Temporal_Internal_Bridge_BridgeException(
            spl_ce_RuntimeException);
    temporal_ce_rpc_exception =
        register_class_Temporal_Internal_Bridge_RpcException(
            temporal_ce_bridge_exception);
    (void)register_class_Temporal_Internal_Bridge_DeadlockError(zend_ce_error);
    temporal_ce_runtime = register_class_Temporal_Internal_Bridge_Runtime();

    temporal_runtime_handlers = *zend_get_std_object_handlers();
    temporal_runtime_handlers.offset = offsetof(temporal_obj, std);
    temporal_runtime_handlers.clone_obj = NULL;
    temporal_runtime_handlers.free_obj = temporal_runtime_free;

    temporal_ce_runtime->create_object = rapira_object_create;
    temporal_ce_runtime->default_object_handlers = &temporal_runtime_handlers;
}
