#ifndef RAPIRA_SAPI_INTERNAL_H
#define RAPIRA_SAPI_INTERNAL_H

#include "rapira_sapi.h"

// SAPI-internal class entries not exposed to plugins or bindgen.
extern zend_class_entry *rapira_ce_internal_future;
extern zend_class_entry *rapira_ce_log_level;
extern zend_class_entry *rapira_ce_mode;
extern zend_class_entry *rapira_ce_no_dispatcher_error;
extern zend_class_entry *rapira_ce_not_in_worker_mode_error;

// Module startup registration helpers called by PHP_MINIT_FUNCTION(rapira).
void rapira_register_future_classes(void);
void rapira_register_otel_classes(void);
void rapira_dispatcher_minit(void);

// Dispatcher state helpers (rapira_dispatcher.c).
void rapira_set_dispatcher(int mode, const rapira_plugin *plugin,
                           const char *name, size_t name_len);
int rapira_current_mode(void);
void rapira_dispatcher_release(void);
void rapira_dispatcher_forget(void);

// Execution timer and timeout INI controls (rapira_timer.c).
void rapira_timer_init_process(bool disable_timeouts);
void rapira_timer_init_thread(bool cpu_clock);
void rapira_timer_clear_deferred(void);
void rapira_timer_leave_rust_nobail(void);
void rapira_timer_set_rshutdown(bool active);
void rapira_finish_response_nobail(bool flush_failed);
void rapira_timer_use_cpu_clock(void);
void rapira_timer_reset_before_shutdown(void);
void rapira_timer_reset_after_shutdown(void);
void rapira_receive_untimed(void);
void rapira_receive_timed(void);
void rapira_extend_timeout(void);
void rapira_lock_timeouts(void);
bool rapira_are_timeouts_disabled(void);
void rapira_disable_execution_timeout(void);

// Request body stream and php:// wrapper hooks (rapira_body.c).
void rapira_body_install_hooks(bool cli_mode);
void rapira_body_thread_init(void);
void rapira_release_body(void);

// OPcache inspection and reset helpers (rapira_opcache.c).
bool rapira_opcache_enabled(void);
int rapira_opcache_state(zend_long *last_restart);
void rapira_opcache_reset(void);

// SAPI mode, hooks, and CLI execution (module.c).
void rapira_set_cli_mode(bool enabled);
void rapira_install_request_hooks(void);
void rapira_clear_had_fatal(void);
bool rapira_take_had_fatal(void);
bool rapira_cli_execute_script(const char *script_path);

// Rust callbacks invoked only from SAPI C modules.
extern void rapira_rs_finish_response(bool flush_failed);
extern void rapira_rs_env_clear(void);
extern void rapira_rs_otel_export_span(zend_object *span);

// Looks up a declared property descriptor during MINIT.
static zend_always_inline const zend_property_info *
rapira_prop_info(zend_class_entry *ce, const char *name, size_t len) {
    return zend_hash_str_find_ptr(&ce->properties_info, name, len);
}

// Returns a writable slot for a final readonly property, or throws the exact
// Zend readonly modification error and returns NULL when already initialized.
static zend_always_inline zval *
rapira_readonly_slot(zend_object *obj, const zend_property_info *info) {
    zval *slot = OBJ_PROP(obj, info->offset);
    if (UNEXPECTED(!Z_ISUNDEF_P(slot))) {
        if (!(Z_PROP_FLAG_P(slot) & IS_PROP_REINITABLE)) {
            zend_readonly_property_modification_error(info);
            return NULL;
        }
        zval old;
        ZVAL_COPY_VALUE(&old, slot);
        ZVAL_UNDEF(slot);
        zval_ptr_dtor(&old);
        if (UNEXPECTED(EG(exception))) {
            return NULL;
        }
    }
    Z_PROP_FLAG_P(slot) &= ~(IS_PROP_UNINIT | IS_PROP_REINITABLE);
    return slot;
}

static zend_always_inline bool
rapira_readonly_str(zend_object *obj, const zend_property_info *info,
                    zend_string *value) {
    zval *slot = rapira_readonly_slot(obj, info);
    if (UNEXPECTED(slot == NULL)) {
        return false;
    }
    ZVAL_STR_COPY(slot, value);
    return true;
}

static zend_always_inline bool
rapira_readonly_str_or_null(zend_object *obj, const zend_property_info *info,
                            zend_string *value) {
    zval *slot = rapira_readonly_slot(obj, info);
    if (UNEXPECTED(slot == NULL)) {
        return false;
    }
    if (value != NULL) {
        ZVAL_STR_COPY(slot, value);
    } else {
        ZVAL_NULL(slot);
    }
    return true;
}

static zend_always_inline bool
rapira_readonly_str_or_empty(zend_object *obj, const zend_property_info *info,
                             zend_string *value) {
    zval *slot = rapira_readonly_slot(obj, info);
    if (UNEXPECTED(slot == NULL)) {
        return false;
    }
    if (value != NULL) {
        ZVAL_STR_COPY(slot, value);
    } else {
        ZVAL_EMPTY_STRING(slot);
    }
    return true;
}

static zend_always_inline bool
rapira_readonly_long(zend_object *obj, const zend_property_info *info,
                     zend_long value) {
    zval *slot = rapira_readonly_slot(obj, info);
    if (UNEXPECTED(slot == NULL)) {
        return false;
    }
    ZVAL_LONG(slot, value);
    return true;
}

static zend_always_inline bool
rapira_readonly_bool(zend_object *obj, const zend_property_info *info,
                     bool value) {
    zval *slot = rapira_readonly_slot(obj, info);
    if (UNEXPECTED(slot == NULL)) {
        return false;
    }
    ZVAL_BOOL(slot, value);
    return true;
}

static zend_always_inline bool
rapira_readonly_zval(zend_object *obj, const zend_property_info *info,
                     zval *value) {
    zval *slot = rapira_readonly_slot(obj, info);
    if (UNEXPECTED(slot == NULL)) {
        return false;
    }
    ZVAL_COPY(slot, value);
    return true;
}

static zend_always_inline bool
rapira_readonly_array_or_empty(zend_object *obj, const zend_property_info *info,
                               zval *value) {
    zval *slot = rapira_readonly_slot(obj, info);
    if (UNEXPECTED(slot == NULL)) {
        return false;
    }
    if (value != NULL) {
        ZVAL_COPY(slot, value);
    } else {
        ZVAL_EMPTY_ARRAY(slot);
    }
    return true;
}

#endif // RAPIRA_SAPI_INTERNAL_H
