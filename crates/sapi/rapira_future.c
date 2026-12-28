#include "rapira_sapi_internal.h"

// Outcome state of a host-created Rapira\Internal\Future object.
enum {
    RAPIRA_FUTURE_PENDING = 0,
    RAPIRA_FUTURE_RESOLVED = 1,
    RAPIRA_FUTURE_REJECTED = 2,
};

typedef struct {
    rapira_future_handle handle;
    zval memo;
    uint8_t state;
    zend_object std;
} rapira_future_obj;

static zend_always_inline rapira_future_obj *
rapira_future_from(zend_object *obj) {
    return (rapira_future_obj *)((char *)obj -
                                 offsetof(rapira_future_obj, std));
}

extern bool rapira_rs_future_is_complete(const rapira_future_handle *handle);
extern int rapira_rs_future_await(rapira_future_handle *handle,
                                  int64_t timeout_us, zval *memo,
                                  zend_class_entry **ex_ce);
extern void rapira_rs_future_drop(rapira_future_handle *handle);

zend_class_entry *rapira_ce_internal_future;

static zend_object_handlers rapira_future_handlers;

static void rapira_future_free(zend_object *std) {
    rapira_future_obj *obj = rapira_future_from(std);
    rapira_rs_future_drop(&obj->handle);
    zval_ptr_dtor(&obj->memo);
    zend_object_std_dtor(std);
}

static HashTable *rapira_future_get_gc(zend_object *std, zval **table, int *n) {
    rapira_future_obj *obj = rapira_future_from(std);
    *table = &obj->memo;
    *n = Z_ISUNDEF(obj->memo) ? 0 : 1;
    return NULL;
}

void rapira_register_future_classes(void) {
    rapira_future_handlers = std_object_handlers;
    rapira_future_handlers.clone_obj = NULL;
    rapira_future_handlers.offset = offsetof(rapira_future_obj, std);
    rapira_future_handlers.free_obj = rapira_future_free;
    rapira_future_handlers.get_gc = rapira_future_get_gc;

    rapira_ce_internal_future->create_object = rapira_object_create;
    rapira_ce_internal_future->default_object_handlers =
        &rapira_future_handlers;
}

rapira_future_handle *rapira_future_init_pending(zval *rv) {
    object_init_ex(rv, rapira_ce_internal_future);
    return &rapira_future_from(Z_OBJ_P(rv))->handle;
}

zval *rapira_future_init_resolved(zval *rv) {
    object_init_ex(rv, rapira_ce_internal_future);
    rapira_future_obj *obj = rapira_future_from(Z_OBJ_P(rv));
    obj->state = RAPIRA_FUTURE_RESOLVED;
    return &obj->memo;
}

ZEND_METHOD(Rapira_Internal_Future, isComplete) {
    ZEND_PARSE_PARAMETERS_NONE();
    rapira_future_obj *obj = rapira_future_from(Z_OBJ_P(ZEND_THIS));
    if (obj->state != RAPIRA_FUTURE_PENDING) {
        RETURN_TRUE;
    }
    RETURN_BOOL(rapira_rs_future_is_complete(&obj->handle));
}

ZEND_METHOD(Rapira_Internal_Future, await) {
    zend_long timeout = -1;
    ZEND_PARSE_PARAMETERS_START(0, 1)
    Z_PARAM_OPTIONAL
    Z_PARAM_LONG(timeout)
    ZEND_PARSE_PARAMETERS_END();

    if (timeout < -1) {
        zend_argument_value_error(1, "must be greater than or equal to -1");
        RETURN_THROWS();
    }

    rapira_future_obj *obj = rapira_future_from(Z_OBJ_P(ZEND_THIS));
    if (obj->state == RAPIRA_FUTURE_RESOLVED) {
        RETURN_COPY(&obj->memo);
    }
    if (obj->state == RAPIRA_FUTURE_REJECTED) {
        zval ex;
        ZVAL_COPY(&ex, &obj->memo);
        zend_throw_exception_object(&ex);
        RETURN_THROWS();
    }

    if (rapira_timed_out()) {
        zend_timeout();
    }

    zend_class_entry *ex_ce = NULL;
    bool prev = rapira_timer_enter_rust();
    int status = rapira_rs_future_await(&obj->handle, (int64_t)timeout,
                                        &obj->memo, &ex_ce);
    rapira_timer_leave_rust(prev);
    if (status == RAPIRA_FUTURE_AWAIT_INTERRUPTED || rapira_timed_out()) {
        zend_timeout();
    }

    switch (status) {
    case RAPIRA_FUTURE_AWAIT_RESOLVED:
        obj->state = RAPIRA_FUTURE_RESOLVED;
        RETURN_COPY(&obj->memo);
    case RAPIRA_FUTURE_AWAIT_REJECTED: {
        zend_string *msg =
            Z_TYPE(obj->memo) == IS_STRING ? Z_STR(obj->memo) : NULL;
        ZVAL_UNDEF(&obj->memo);
        zend_class_entry *ce = ex_ce != NULL ? ex_ce : spl_ce_RuntimeException;
        zend_object *ex = msg != NULL
                              ? zend_throw_error_exception(ce, msg, 0, 0)
                              : zend_throw_exception(ce, "future failed", 0);
        if (msg != NULL) {
            zend_string_release(msg);
        }
        ZVAL_OBJ_COPY(&obj->memo, ex);
        obj->state = RAPIRA_FUTURE_REJECTED;
        RETURN_THROWS();
    }
    case RAPIRA_FUTURE_AWAIT_TIMEOUT:
        zend_throw_exception(rapira_ce_timeout_exception,
                             "Future::await() timed out", 0);
        RETURN_THROWS();
    default:
        zend_throw_error(NULL, "Future::await() failed");
        RETURN_THROWS();
    }
}
