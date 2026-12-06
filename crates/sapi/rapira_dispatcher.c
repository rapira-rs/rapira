#include "rapira_sapi.h"

// Rust functions. rapira_rs_receive and rapira_rs_try_receive return false with
// a throw pending, except an empty tryReceive, which returns false with no
// throw
extern void rapira_rs_log_call(zend_string *message, zend_object *level,
                               HashTable *context);
extern bool rapira_rs_receive(int64_t timeout_us, zval *rv, bool *timed_out);
extern bool rapira_rs_try_receive(zval *rv);
extern void rapira_rs_dispatcher_counts(zend_long *pending, zend_long *active);
extern bool rapira_rs_held_is_finalized(const rapira_held *held);
extern bool rapira_rs_held_is_cancelled(const rapira_held *held);
extern int rapira_rs_handle_request(zend_fcall_info *fci,
                                    zend_fcall_info_cache *fcc);

ZEND_TLS int rapira_mode = RAPIRA_MODE_CLASSIC;
ZEND_TLS const rapira_plugin *rapira_plugin_current;
ZEND_TLS const char *rapira_plugin_name;
ZEND_TLS size_t rapira_plugin_name_len;

void rapira_set_dispatcher(int mode, const rapira_plugin *plugin,
                           const char *name, size_t name_len) {
    rapira_mode = mode;
    rapira_plugin_current = mode == RAPIRA_MODE_DISPATCHER ? plugin : NULL;
    rapira_plugin_name = name;
    rapira_plugin_name_len = name_len;
}

int rapira_current_mode(void) { return rapira_mode; }

// the memoized plugin Dispatcher of this cycle; RSHUTDOWN releases it
ZEND_TLS zval rapira_dispatcher_memo;

ZEND_FUNCTION(Rapira_get_version) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_STRINGL(RAPIRA_VERSION, sizeof(RAPIRA_VERSION) - 1);
}

ZEND_FUNCTION(Rapira_get_mode) {
    ZEND_PARSE_PARAMETERS_NONE();

    static const char *const names[] = {
        [RAPIRA_MODE_CLASSIC] = "Classic",
        [RAPIRA_MODE_WORKER] = "Worker",
        [RAPIRA_MODE_DISPATCHER] = "Dispatcher",
    };

    // the case object belongs to the per-request class constant; the copy takes
    // a reference
    RETURN_OBJ_COPY(
        zend_enum_get_case_cstr(rapira_ce_mode, names[rapira_mode]));
}

ZEND_FUNCTION(Rapira_get_dispatcher) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (rapira_mode != RAPIRA_MODE_DISPATCHER) {
        zend_throw_exception(rapira_ce_no_dispatcher_error,
                             "Dispatcher is only available in Mode::Dispatcher",
                             0);
        RETURN_THROWS();
    }
    if (Z_ISUNDEF(rapira_dispatcher_memo)) {
        object_init_ex(&rapira_dispatcher_memo,
                       rapira_plugin_current->dispatcher);
    }
    RETURN_COPY(&rapira_dispatcher_memo);
}

// RSHUTDOWN calls it after the shutdown functions
void rapira_dispatcher_release(void) {
    zval_ptr_dtor(&rapira_dispatcher_memo);
    ZVAL_UNDEF(&rapira_dispatcher_memo);
}

// A bailout in RSHUTDOWN skips the release. The object store teardown frees
// the object, so this function clears the zval and calls no dtor.
void rapira_dispatcher_forget(void) { ZVAL_UNDEF(&rapira_dispatcher_memo); }

// a nested handle_request() would rebind SG(server_context) over the live unit
ZEND_TLS bool rapira_in_handle_request = false;

ZEND_FUNCTION(Rapira_handle_request) {
    zend_fcall_info fci;
    zend_fcall_info_cache fcc;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_FUNC(fci, fcc)
    ZEND_PARSE_PARAMETERS_END();

    if (rapira_mode != RAPIRA_MODE_WORKER) {
        zend_throw_exception(rapira_ce_not_in_worker_mode_error,
                             "Requests are only handed out in Mode::Worker", 0);
        RETURN_THROWS();
    }
    if (rapira_in_handle_request) {
        zend_throw_error(
            NULL, "handle_request() may not be called from inside its handler");
        RETURN_THROWS();
    }
    rapira_in_handle_request = true;
    int action = rapira_rs_handle_request(&fci, &fcc);
    rapira_in_handle_request = false;
    if (action == RAPIRA_HANDLE_RECYCLE) {
        // Rust sealed the response. Unwind, so that no PHP code runs after the
        // longjmp
        zend_bailout();
    }
    RETURN_BOOL(action == RAPIRA_HANDLE_CONTINUE);
}

ZEND_FUNCTION(Rapira_log) {
    zend_string *message = NULL;
    zval *level = NULL;
    HashTable *context = NULL;
    ZEND_PARSE_PARAMETERS_START(1, 3)
    Z_PARAM_STR(message)
    Z_PARAM_OPTIONAL
    // the log level is a PHP enum, so ZPP parses it as an object of that class
    Z_PARAM_OBJECT_OF_CLASS(level, rapira_ce_log_level)
    Z_PARAM_ARRAY_HT(context)
    ZEND_PARSE_PARAMETERS_END();

    rapira_rs_log_call(message, level ? Z_OBJ_P(level) : NULL, context);

    // log() never throws, so drop an exception from a context jsonSerialize()
    if (EG(exception) && !zend_is_unwind_exit(EG(exception)) &&
        !zend_is_graceful_exit(EG(exception))) {
        zend_clear_exception();
    }
}

// The store also holds engine objects that PHP code never receives, such as
// the iterator of a foreach. The engine does not register their classes, so
// these classes are not linked:
// https://github.com/php/php-src/blob/php-8.5.12/Zend/zend_iterators.c#L60
static bool rapira_object_is_visible(const zend_object *obj) {
    return IS_OBJ_VALID(obj) && (obj->ce->ce_flags & ZEND_ACC_LINKED);
}

ZEND_FUNCTION(Rapira_count_objects) {
    ZEND_PARSE_PARAMETERS_NONE();

    array_init(return_value);
    const zend_objects_store *store = &EG(objects_store);
    for (uint32_t handle = 1; handle < store->top; handle++) {
        const zend_object *obj = store->object_buckets[handle];
        if (!rapira_object_is_visible(obj)) {
            continue;
        }
        zval *count = zend_hash_lookup(Z_ARRVAL_P(return_value), obj->ce->name);
        if (Z_TYPE_P(count) == IS_NULL) {
            ZVAL_LONG(count, 1);
        } else {
            Z_LVAL_P(count)++;
        }
    }
}

ZEND_FUNCTION(Rapira_get_objects) {
    HashTable *classes = NULL;
    ZEND_PARSE_PARAMETERS_START(0, 1)
    Z_PARAM_OPTIONAL
    Z_PARAM_ARRAY_HT(classes)
    ZEND_PARSE_PARAMETERS_END();

    // a name that is not loaded has no instance, so it gets no entry
    HashTable wanted;
    zend_hash_init(&wanted, 0, NULL, NULL, false);
    uint32_t names = classes ? zend_hash_num_elements(classes) : 0;
    if (names != 0) {
        zval *name;
        ZEND_HASH_FOREACH_VAL(classes, name) {
            ZVAL_DEREF(name);
            if (Z_TYPE_P(name) != IS_STRING) {
                zend_hash_destroy(&wanted);
                zend_argument_type_error(
                    1, "must be an array of class names, %s given",
                    zend_zval_value_name(name));
                RETURN_THROWS();
            }
            zend_class_entry *ce = zend_lookup_class_ex(
                Z_STR_P(name), NULL, ZEND_FETCH_CLASS_NO_AUTOLOAD);
            if (ce) {
                zend_hash_next_index_insert_ptr(&wanted, ce);
            }
        }
        ZEND_HASH_FOREACH_END();
    }

    // the engine does not export the WeakMap class entry
    object_init_ex(return_value, zend_hash_str_find_ptr(EG(class_table),
                                                        ZEND_STRL("weakmap")));
    if (names != 0 && zend_hash_num_elements(&wanted) == 0) {
        zend_hash_destroy(&wanted);
        return;
    }
    zend_object *map = Z_OBJ_P(return_value);
    zval null;
    ZVAL_NULL(&null);
    const zend_objects_store *store = &EG(objects_store);
    for (uint32_t handle = 1; handle < store->top; handle++) {
        zend_object *obj = store->object_buckets[handle];
        if (!rapira_object_is_visible(obj) || obj == map) {
            continue;
        }
        bool match = names == 0;
        zend_class_entry *ce;
        ZEND_HASH_FOREACH_PTR(&wanted, ce) {
            if (instanceof_function(obj->ce, ce)) {
                match = true;
                break;
            }
        }
        ZEND_HASH_FOREACH_END();
        if (match) {
            zval key;
            ZVAL_OBJ(&key, obj);
            map->handlers->write_dimension(map, &key, &null);
        }
    }
    zend_hash_destroy(&wanted);
}

// the name of the root TOML section of the plugin
ZEND_FUNCTION(rapira_sapi_dispatcher_name) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_STRINGL(rapira_plugin_name, rapira_plugin_name_len);
}

// Rust calls it for the unit that it pulled (exchange/receive.rs), so the
// object gets the class of its unit. Rust writes the held word at the address
// that this returns.
rapira_held *rapira_unit_object(zval *rv, zend_class_entry *ce) {
    object_init_ex(rv, ce);
    return rapira_held_of(Z_OBJ_P(rv));
}

ZEND_FUNCTION(rapira_sapi_receive) {
    zend_long timeout = -1;
    ZEND_PARSE_PARAMETERS_START(0, 1)
    Z_PARAM_OPTIONAL
    Z_PARAM_LONG(timeout)
    ZEND_PARSE_PARAMETERS_END();

    if (timeout < -1) {
        zend_argument_value_error(1, "must be greater than or equal to -1");
        RETURN_THROWS();
    }
    if (rapira_timed_out()) {
        zend_timeout();
    }
    bool timed_out = false;
    bool ok = rapira_rs_receive((int64_t)timeout, return_value, &timed_out);
    if (timed_out || rapira_timed_out()) {
        zend_timeout();
    }
    RAPIRA_RETURN_THROWS_UNLESS(ok, "receive");
}

ZEND_FUNCTION(rapira_sapi_try_receive) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (rapira_timed_out()) {
        zend_timeout();
    }
    bool ok = rapira_rs_try_receive(return_value);
    if (rapira_timed_out()) {
        zend_timeout();
    }
    if (!ok) {
        if (EG(exception)) {
            RETURN_THROWS();
        }
        RETURN_NULL();
    }
}

ZEND_FUNCTION(rapira_sapi_get_info) {
    ZEND_PARSE_PARAMETERS_NONE();
    object_init_ex(return_value, rapira_plugin_current->info);
    rapira_dispatcher_info_obj *info =
        rapira_dispatcher_info_from(Z_OBJ_P(return_value));
    rapira_rs_dispatcher_counts(&info->pending, &info->active);
}

ZEND_FUNCTION(rapira_sapi_pending_count) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_LONG(rapira_dispatcher_info_from(Z_OBJ_P(ZEND_THIS))->pending);
}

ZEND_FUNCTION(rapira_sapi_active_count) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_LONG(rapira_dispatcher_info_from(Z_OBJ_P(ZEND_THIS))->active);
}

ZEND_FUNCTION(rapira_sapi_is_finalized) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_BOOL(
        rapira_rs_held_is_finalized(rapira_held_of(Z_OBJ_P(ZEND_THIS))));
}

ZEND_FUNCTION(rapira_sapi_is_cancelled) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_BOOL(
        rapira_rs_held_is_cancelled(rapira_held_of(Z_OBJ_P(ZEND_THIS))));
}

ZEND_FUNCTION(rapira_sapi_dispatcher_construct) {
    zend_throw_error(NULL,
                     "host-created; obtain it from \\Rapira\\get_dispatcher()");
    RETURN_THROWS();
}

ZEND_FUNCTION(rapira_sapi_host_created) {
    zend_throw_error(NULL, "host-created");
    RETURN_THROWS();
}
