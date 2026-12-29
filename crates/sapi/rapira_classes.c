#include "rapira_sapi_internal.h"

#include <Zend/zend_fibers.h>
#ifdef HAVE_PHP_SESSION
#include <ext/session/php_session.h>
#endif
#include <ext/standard/head.h>

#include "rapira_arginfo.h"
#include "rapira_exception_arginfo.h"

zend_class_entry *rapira_ce_throwable;
zend_class_entry *rapira_ce_work;
zend_class_entry *rapira_ce_dispatcher;
zend_class_entry *rapira_ce_dispatcher_info;
zend_class_entry *rapira_ce_log_level;
zend_class_entry *rapira_ce_mode;

zend_class_entry *rapira_ce_closed_exception;
zend_class_entry *rapira_ce_timeout_exception;
zend_class_entry *rapira_ce_work_discarded_exception;
zend_class_entry *rapira_ce_no_dispatcher_error;
zend_class_entry *rapira_ce_not_in_worker_mode_error;
zend_class_entry *rapira_ce_already_finalized_error;
zend_class_entry *rapira_ce_no_client_error;

zend_class_entry *rapira_ce_inet_address;
zend_class_entry *rapira_ce_unix_address;
zend_class_entry *rapira_ce_tls;

static struct {
    const zend_property_info *ip;
    const zend_property_info *port;
} rapira_inet_props;

static const zend_property_info *rapira_unix_prop_path;

static struct {
    const zend_property_info *version;
    const zend_property_info *cipher;
    const zend_property_info *negotiated_protocol;
    const zend_property_info *requested_server_name;
    const zend_property_info *cert_serial;
    const zend_property_info *cert_organization;
    const zend_property_info *cert_fingerprint;
} rapira_tls_props;

// This file keeps its own copies, because std_object_handlers is shared engine
// state. A plugin's Dispatcher class gets the std handlers without clone, and
// its DispatcherInfo class gets the rapira_dispatcher_info_obj layout.
static zend_object_handlers rapira_dispatcher_handlers;
static zend_object_handlers rapira_info_handlers;
static zend_object_handlers rapira_unit_handlers;

static void rapira_unit_free(zend_object *std) {
    rapira_unit_obj *unit = rapira_unit_from(std);
    rapira_rs_held_drop(&unit->held);
    // No-op on IS_UNDEF for unused or unpopulated memo slots.
    zval_ptr_dtor(&unit->memos[0]);
    zval_ptr_dtor(&unit->memos[1]);
    zend_object_std_dtor(std);
}

static HashTable *rapira_unit_get_gc(zend_object *std, zval **table, int *n) {
    rapira_unit_obj *unit = rapira_unit_from(std);
    *table = unit->memos;
    *n = 2;
    return NULL;
}

const rapira_plugin_hooks *rapira_plugins;
size_t rapira_plugin_count;

// create_object for a class whose default_object_handlers set .offset. The C
// prefix is before std, and zend_object_alloc zeroes it
// (Zend/zend_objects_API.h), so NULL and IS_UNDEF fields need no assignment.
zend_object *rapira_object_create(zend_class_entry *ce) {
    size_t offset = ce->default_object_handlers->offset;
    char *obj = zend_object_alloc(offset + sizeof(zend_object), ce);
    zend_object *std = (zend_object *)(obj + offset);
    zend_object_std_init(std, ce);
    object_properties_init(std, ce);
    return std;
}

ZEND_METHOD(Rapira_InetAddress, __construct) {
    zend_string *ip;
    zend_long port;
    ZEND_PARSE_PARAMETERS_START(2, 2)
    Z_PARAM_STR(ip)
    Z_PARAM_LONG(port)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    if (!rapira_readonly_str(obj, rapira_inet_props.ip, ip) ||
        !rapira_readonly_long(obj, rapira_inet_props.port, port)) {
        RETURN_THROWS();
    }
}

ZEND_METHOD(Rapira_UnixAddress, __construct) {
    zend_string *path;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_STR_OR_NULL(path)
    ZEND_PARSE_PARAMETERS_END();

    if (!rapira_readonly_str_or_null(Z_OBJ_P(ZEND_THIS), rapira_unix_prop_path,
                                     path)) {
        RETURN_THROWS();
    }
}

ZEND_METHOD(Rapira_Tls, __construct) {
    zend_string *version, *cipher, *negotiated, *server_name, *serial, *org,
        *fingerprint;
    ZEND_PARSE_PARAMETERS_START(7, 7)
    Z_PARAM_STR(version)
    Z_PARAM_STR_OR_NULL(cipher)
    Z_PARAM_STR_OR_NULL(negotiated)
    Z_PARAM_STR_OR_NULL(server_name)
    Z_PARAM_STR_OR_NULL(serial)
    Z_PARAM_STR_OR_NULL(org)
    Z_PARAM_STR_OR_NULL(fingerprint)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *obj = Z_OBJ_P(ZEND_THIS);
    if (!rapira_readonly_str(obj, rapira_tls_props.version, version) ||
        !rapira_readonly_str_or_null(obj, rapira_tls_props.cipher, cipher) ||
        !rapira_readonly_str_or_null(obj, rapira_tls_props.negotiated_protocol,
                                     negotiated) ||
        !rapira_readonly_str_or_null(
            obj, rapira_tls_props.requested_server_name, server_name) ||
        !rapira_readonly_str_or_null(obj, rapira_tls_props.cert_serial,
                                     serial) ||
        !rapira_readonly_str_or_null(obj, rapira_tls_props.cert_organization,
                                     org) ||
        !rapira_readonly_str_or_null(obj, rapira_tls_props.cert_fingerprint,
                                     fingerprint)) {
        RETURN_THROWS();
    }
}

bool rapira_address_arg(zval *zv, uint32_t num) {
    if (Z_TYPE_P(zv) == IS_OBJECT) {
        zend_class_entry *ce = Z_OBJCE_P(zv);
        if (ce == rapira_ce_inet_address || ce == rapira_ce_unix_address) {
            return true;
        }
    }
    zend_argument_type_error(
        num,
        "must be of type Rapira\\InetAddress|Rapira\\UnixAddress, %s given",
        zend_zval_value_name(zv));
    return false;
}

static void rapira_register_classes(void) {
    rapira_ce_throwable =
        register_class_Rapira_Exception_RapiraThrowable(zend_ce_throwable);

    rapira_ce_closed_exception =
        register_class_Rapira_Exception_ClosedException(spl_ce_RuntimeException,
                                                        rapira_ce_throwable);
    rapira_ce_timeout_exception =
        register_class_Rapira_Exception_TimeoutException(
            spl_ce_RuntimeException, rapira_ce_throwable);
    rapira_ce_work_discarded_exception =
        register_class_Rapira_Exception_WorkDiscardedException(
            spl_ce_RuntimeException, rapira_ce_throwable);
    rapira_ce_no_dispatcher_error =
        register_class_Rapira_Exception_NoDispatcherError(zend_ce_error,
                                                          rapira_ce_throwable);
    rapira_ce_not_in_worker_mode_error =
        register_class_Rapira_Exception_NotInWorkerModeError(
            zend_ce_error, rapira_ce_throwable);
    rapira_ce_already_finalized_error =
        register_class_Rapira_Exception_AlreadyFinalizedError(
            zend_ce_error, rapira_ce_throwable);
    rapira_ce_no_client_error = register_class_Rapira_Exception_NoClientError(
        zend_ce_error, rapira_ce_throwable);

    rapira_ce_log_level = register_class_Rapira_LogLevel();
    rapira_ce_mode = register_class_Rapira_Mode();
    rapira_ce_work = register_class_Rapira_Work();
    rapira_ce_dispatcher_info = register_class_Rapira_DispatcherInfo();
    rapira_ce_dispatcher = register_class_Rapira_Dispatcher();
    zend_class_entry *ce_future = register_class_Rapira_Future();
    rapira_ce_internal_future =
        register_class_Rapira_Internal_Future(ce_future);
    rapira_register_future_classes();

    rapira_ce_inet_address = register_class_Rapira_InetAddress();
    rapira_inet_props.ip =
        rapira_prop_info(rapira_ce_inet_address, ZEND_STRL("ip"));
    rapira_inet_props.port =
        rapira_prop_info(rapira_ce_inet_address, ZEND_STRL("port"));

    rapira_ce_unix_address = register_class_Rapira_UnixAddress();
    rapira_unix_prop_path =
        rapira_prop_info(rapira_ce_unix_address, ZEND_STRL("path"));

    rapira_ce_tls = register_class_Rapira_Tls();
    rapira_tls_props.version =
        rapira_prop_info(rapira_ce_tls, ZEND_STRL("version"));
    rapira_tls_props.cipher =
        rapira_prop_info(rapira_ce_tls, ZEND_STRL("cipher"));
    rapira_tls_props.negotiated_protocol =
        rapira_prop_info(rapira_ce_tls, ZEND_STRL("negotiatedProtocol"));
    rapira_tls_props.requested_server_name =
        rapira_prop_info(rapira_ce_tls, ZEND_STRL("requestedServerName"));
    rapira_tls_props.cert_serial =
        rapira_prop_info(rapira_ce_tls, ZEND_STRL("certSerial"));
    rapira_tls_props.cert_organization =
        rapira_prop_info(rapira_ce_tls, ZEND_STRL("certOrganization"));
    rapira_tls_props.cert_fingerprint =
        rapira_prop_info(rapira_ce_tls, ZEND_STRL("certFingerprint"));

    rapira_register_otel_classes();
    rapira_dispatcher_minit();

    // With clone_obj NULL, the engine throws on clone
    // (Zend/zend_vm_def.h:6050-6056).
    rapira_dispatcher_handlers = std_object_handlers;
    rapira_dispatcher_handlers.clone_obj = NULL;

    rapira_info_handlers = std_object_handlers;
    rapira_info_handlers.clone_obj = NULL;
    rapira_info_handlers.offset = offsetof(rapira_dispatcher_info_obj, std);

    rapira_unit_handlers = std_object_handlers;
    rapira_unit_handlers.clone_obj = NULL;
    rapira_unit_handlers.offset = offsetof(rapira_unit_obj, std);
    rapira_unit_handlers.free_obj = rapira_unit_free;
    rapira_unit_handlers.get_gc = rapira_unit_get_gc;
}

// Reflection does not skip the constructor of a final class with
// create_object, so only get_dispatcher() creates the Dispatcher object.
void rapira_plugin_wire(const rapira_plugin *plugin) {
    plugin->dispatcher->create_object = rapira_object_create;
    plugin->dispatcher->default_object_handlers = &rapira_dispatcher_handlers;
    plugin->info->create_object = rapira_object_create;
    plugin->info->default_object_handlers = &rapira_info_handlers;
}

void rapira_unit_wire(zend_class_entry *ce) {
    ce->create_object = rapira_object_create;
    ce->default_object_handlers = &rapira_unit_handlers;
}

// The plugin classes extend the base classes, so the base classes register
// first.
PHP_MINIT_FUNCTION(rapira) {
#if PHP_VERSION_ID >= 80500
    rapira_vfs_minit();
#endif
    rapira_lock_timeouts();
    rapira_register_classes();
    for (size_t i = 0; i < rapira_plugin_count; i++) {
        if (rapira_plugins[i].register_classes != NULL) {
            rapira_plugins[i].register_classes();
        }
    }
    return SUCCESS;
}

// RINIT runs one time in each php_request_startup, after that function arms the
// execution timer.
// https://github.com/php/php-src/blob/php-8.6.0/main/main.c#L1886-L1917
PHP_RINIT_FUNCTION(rapira) {
    rapira_timer_use_cpu_clock();
    return SUCCESS;
}

// On fatal error, timeout, or OOM, PHP marks objects destructed so
// zend_fiber_object_destroy() never runs, and zend_fiber_object_free() never
// frees suspended Fiber C stacks (2 MiB mmap + guard VMA per Fiber). Reclaim
// those stacks during RSHUTDOWN before the object store frees the objects.
static void rapira_reclaim_leaked_fibers(void) {
    if (zend_ce_fiber == NULL) {
        return;
    }
    const zend_objects_store *store = &EG(objects_store);
    if (store->object_buckets == NULL) {
        return;
    }
    for (uint32_t handle = 1; handle < store->top; handle++) {
        zend_object *obj = store->object_buckets[handle];
        if (!IS_OBJ_VALID(obj) || obj->ce != zend_ce_fiber) {
            continue;
        }
        zend_fiber *fiber =
            (zend_fiber *)((char *)obj - offsetof(zend_fiber, std));
        if (fiber->context.status == ZEND_FIBER_STATUS_SUSPENDED &&
            fiber->caller == NULL && fiber->context.stack != NULL) {
            fiber->context.status = ZEND_FIBER_STATUS_DEAD;
            fiber->context.cleanup = NULL;
            zend_fiber_destroy_context(&fiber->context);
            fiber->context.stack = NULL;
        }
    }
}

PHP_RSHUTDOWN_FUNCTION(rapira) {
    rapira_timer_set_rshutdown(true);
#ifdef HAVE_PHP_SESSION
    // The session RSHUTDOWN runs after this one (zend_collect_module_handlers),
    // so write the session before the response leaves.
    if (PS(session_status) == php_session_active) {
        zend_try { php_session_flush(true); }
        zend_end_try();
    }
#endif
    // php_header runs the header callback of the app. From php-8.4.28 and
    // php-8.5.13, a bailout that leaves an RSHUTDOWN ends the process:
    // https://github.com/php/php-src/security/advisories/GHSA-g3vh-838c-65v7
    // An output handler bailout leaves OG(running) set until
    // php_output_deactivate. Skip php_header so it cannot commit a 200 head.
    if (OG(running) != NULL) {
        rapira_finish_response_nobail(true);
    } else {
        zend_try { php_header(); }
        zend_catch {
            rapira_finish_response_nobail(true);
            if (CG(unclean_shutdown)) {
                rapira_reclaim_leaked_fibers();
            }
            rapira_timer_set_rshutdown(false);
            return FAILURE;
        }
        zend_end_try();
        rapira_finish_response_nobail(false);
    }
    rapira_dispatcher_release();
    for (size_t i = 0; i < rapira_plugin_count; i++) {
        if (rapira_plugins[i].rshutdown != NULL) {
            rapira_plugins[i].rshutdown();
        }
    }
    if (CG(unclean_shutdown)) {
        rapira_reclaim_leaked_fibers();
    }
    rapira_timer_set_rshutdown(false);
    return SUCCESS;
}

// The module entry is in this file, because ext_functions is file-static in
// rapira_arginfo.h, and only this file includes it.
// clang-format off
zend_module_entry rapira_module_entry = {
    STANDARD_MODULE_HEADER,
    "rapira",
    ext_functions,
    PHP_MINIT(rapira),
    NULL,
    PHP_RINIT(rapira),
    PHP_RSHUTDOWN(rapira),
    NULL,
    RAPIRA_VERSION,
    STANDARD_MODULE_PROPERTIES};
// clang-format on
