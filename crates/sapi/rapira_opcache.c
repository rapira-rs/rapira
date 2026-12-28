#include "rapira_sapi_internal.h"

#include <Zend/zend_extensions.h>

// OPcache clears its startup hook if it cannot start.
// https://github.com/php/php-src/blob/php-8.6.0/ext/opcache/ZendAccelerator.c#L3073-L3102
bool rapira_opcache_enabled(void) {
    const zend_extension *opcache = zend_get_extension("Zend OPcache");
    if (!opcache || !opcache->startup) {
        return false;
    }
    zend_string *enabled = zend_ini_str(ZEND_STRL("opcache.enable"), false);
    return enabled && zend_ini_parse_bool(enabled);
}

// Returns NULL when opcache.restrict_api is set. php-src refuses the API with a
// warning when path_translated is not under restrict_api, and the host calls
// run outside a unit, where path_translated is NULL
// (zend_accelerator_module.c:65). The lookup runs at each call, because on PHP
// 8.4 opcache.so can load after this module.
static zend_function *rapira_opcache_function(const char *name) {
    const char *restrict_api =
        zend_ini_string(ZEND_STRL("opcache.restrict_api"), false);
    if (restrict_api != NULL && *restrict_api != '\0') {
        return NULL;
    }
    return zend_hash_str_find_ptr(CG(function_table), name, strlen(name));
}

// The OPcache state of this process as flags. Value 1: OPcache serves this app
// instance. Value 2: a restart is pending. Value 4: a restart runs now. -1: no
// OPcache, opcache.file_cache_only, opcache.restrict_api or a memory_limit
// error in this request. *last_restart gets last_restart_time, which a restart
// changes after it turns OPcache on again
// (ZEND_RINIT_FUNCTION(zend_accelerator)). opcache_get_status() is the only
// exported reader. It needs an active request.
int rapira_opcache_state(zend_long *last_restart) {
#ifdef ZEND_HAS_OOM
    // After a memory_limit error, php-src calls no function until the request
    // shutdown. zend_call_function() fails, and a debug build can assert.
    // https://github.com/php/php-src/blob/8eb02dbaa339613075d1c9db9f130eb7e4c8af73/Zend/zend_execute_API.c#L849-L853
    if (ZEND_HAS_OOM()) {
        return -1;
    }
#endif
    zend_function *fn = rapira_opcache_function("opcache_get_status");
    if (fn == NULL) {
        return -1;
    }
    zval scripts, status;
    ZVAL_FALSE(&scripts);
    zend_fcall_info fci = {
        .size = sizeof(fci),
        .retval = &status,
        .params = &scripts,
        .param_count = 1,
    };
    ZVAL_UNDEF(&fci.function_name);
    zend_fcall_info_cache fcc = {.function_handler = fn};
    int state = -1;
    // The call allocates, and a memory_limit bailout with no jump target is
    // exit(-1) (zend.c:1265). From php-8.4.27 and php-8.5.12, every call fails
    // after a memory_limit fatal error (zend_execute_API.c:838), and
    // zend_call_known_function then raises E_CORE_ERROR.
    zend_try {
        // With file_cache_only the array has no restart keys
        // (zend_accelerator_module.c:705).
        if (zend_call_function(&fci, &fcc) == SUCCESS &&
            Z_TYPE(status) == IS_ARRAY &&
            !zend_hash_str_exists(Z_ARRVAL(status),
                                  ZEND_STRL("file_cache_only"))) {
            HashTable *ht = Z_ARRVAL(status);
            zval *on = zend_hash_str_find(ht, ZEND_STRL("opcache_enabled"));
            zval *pending =
                zend_hash_str_find(ht, ZEND_STRL("restart_pending"));
            zval *running =
                zend_hash_str_find(ht, ZEND_STRL("restart_in_progress"));
            zval *stats =
                zend_hash_str_find(ht, ZEND_STRL("opcache_statistics"));
            zval *last =
                stats != NULL && Z_TYPE_P(stats) == IS_ARRAY
                    ? zend_hash_str_find(Z_ARRVAL_P(stats),
                                         ZEND_STRL("last_restart_time"))
                    : NULL;
            state = (on != NULL && Z_TYPE_P(on) == IS_TRUE ? 1 : 0) |
                    (pending != NULL && Z_TYPE_P(pending) == IS_TRUE ? 2 : 0) |
                    (running != NULL && Z_TYPE_P(running) == IS_TRUE ? 4 : 0);
            *last_restart =
                last != NULL && Z_TYPE_P(last) == IS_LONG ? Z_LVAL_P(last) : 0;
        }
        zval_ptr_dtor(&status);
    }
    zend_catch { return -1; }
    zend_end_try();
    return state;
}

// Calls opcache_reset(). It does nothing without OPcache or with
// opcache.restrict_api. It needs an active request. The zend_try has the same
// reason as the one in rapira_opcache_state.
void rapira_opcache_reset(void) {
    zend_function *fn = rapira_opcache_function("opcache_reset");
    if (fn == NULL) {
        return;
    }
    zval retval;
    ZVAL_UNDEF(&retval);
    zend_fcall_info fci = {
        .size = sizeof(fci),
        .retval = &retval,
    };
    ZVAL_UNDEF(&fci.function_name);
    zend_fcall_info_cache fcc = {.function_handler = fn};
    zend_try {
        zend_call_function(&fci, &fcc);
        zval_ptr_dtor(&retval);
    }
    zend_end_try();
}
