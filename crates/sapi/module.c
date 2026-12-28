#include "rapira_sapi_internal.h"

#include <Zend/zend_observer.h>
#ifdef HAVE_PHP_SESSION
#include <ext/session/php_session.h>
#endif
#include <ext/standard/basic_functions.h>
#include <ext/standard/head.h>
#include <unistd.h>

static bool rapira_cli_mode = false;

void rapira_set_cli_mode(bool enabled) { rapira_cli_mode = enabled; }

// True while rapira_run_handler runs the handler and its shutdown functions.
ZEND_TLS bool rapira_in_handler = false;

// PHP passes the original buffer to the SAPI when an output handler
// throws. Keep those bytes and their headers out of the explicit flush.
ZEND_TLS bool rapira_finishing = false;

bool rapira_flush_failed(void) {
    return rapira_finishing && EG(exception) != NULL;
}

// php_handle_aborted_connection (main.c:2722) longjmps past Rust's
// catch_unwind. In worker mode a bailout runs the boot again, so the abort ends
// only the unit. The handler stops as on exit(), and the teardown drops the
// output. Skip client-abort handling when a timeout already fired so Zend
// raises its timeout error instead of UnwindExit or PHP_CONNECTION_ABORTED.
static void rapira_abort_connection(void) {
    if (rapira_timed_out()) {
        return;
    }
    if (rapira_current_mode() != RAPIRA_MODE_WORKER) {
        if (rapira_cli_mode) {
            EG(exit_status) = 255;
        }
        php_handle_aborted_connection();
    } else {
        PG(connection_status) = PHP_CONNECTION_ABORTED;
        php_output_set_status(PHP_OUTPUT_DISABLED);
        if (rapira_in_handler && !PG(ignore_user_abort) && !EG(exception) &&
            EG(current_execute_data) != NULL) {
            zend_throw_unwind_exit();
        }
    }
}

extern size_t rapira_rs_ub_write(const char *str, size_t len, bool *aborted);
size_t rapira_ub_write(const char *str, size_t len) {
    if (rapira_flush_failed()) {
        return len;
    }
    bool aborted = false;
    bool prev = rapira_timer_enter_rust();
    size_t written = rapira_rs_ub_write(str, len, &aborted);
    rapira_timer_leave_rust(prev);
    if (aborted) {
        rapira_abort_connection();
    }
    return written;
}

// Runs sapi_send_headers() and client-abort handling in C so neither a
// header_register_callback() bailout nor php_handle_aborted_connection() can
// longjmp across a Rust catch_unwind frame.
extern bool rapira_rs_flush(void);
void rapira_flush(void *server_context) {
    if (server_context == NULL || EG(exception) != NULL) {
        return;
    }
    if (!SG(headers_sent)) {
        if (sapi_send_headers() == FAILURE || EG(exception) != NULL) {
            return;
        }
    }
    bool prev = rapira_timer_enter_rust();
    bool flushed = rapira_rs_flush();
    rapira_timer_leave_rust(prev);
    if (!flushed) {
        rapira_abort_connection();
    }
}

// Sets the flag on a bailout, restores any deferred timer scope, and closes
// the observer frames the longjmp skips.
#define RAPIRA_GUARD(stmt, flag, base)                                         \
    zend_try { stmt; }                                                         \
    zend_catch {                                                               \
        (flag) = RAPIRA_BAILOUT;                                               \
        rapira_timer_leave_rust_nobail();                                      \
        rapira_observer_end_to(base);                                          \
    }                                                                          \
    zend_end_try()

static bool rapira_report_uncaught(bool call_handler);

PHP_FUNCTION(rapira_finish_request) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (rapira_cli_mode) {
        zend_throw_error(
            NULL, "rapira_finish_request() is not available in CLI mode");
        RETURN_THROWS();
    }
    if (rapira_current_mode() == RAPIRA_MODE_DISPATCHER) {
        // Without this check it would flush the app ob buffers into the log.
        zend_throw_error(
            NULL, "rapira_finish_request() is not available in dispatcher "
                  "mode; finalize the unit that receive() returned");
        RETURN_THROWS();
    }
    if (rapira_finishing) {
        RETURN_FALSE;
    }
    rapira_finishing = true;
    zend_try {
        php_output_end_all();
        if (!EG(exception)) {
            php_header();
        }
    }
    zend_catch {
        rapira_finishing = false;
        rapira_finish_response_nobail(true);
        zend_bailout();
    }
    zend_end_try();
    bool failed = rapira_flush_failed();
    rapira_finishing = false;
    bool prev = rapira_timer_enter_rust();
    rapira_rs_finish_response(failed);
    rapira_timer_leave_rust(prev);
    if (failed) {
        if (!zend_is_unwind_exit(EG(exception)) &&
            !zend_is_graceful_exit(EG(exception))) {
            rapira_report_uncaught(false);
        }
        // Let the VM release the handler frame and its arguments.
        if (!EG(exception)) {
            zend_throw_unwind_exit();
        }
        RETURN_THROWS();
    }
    RETURN_TRUE;
}

// RSHUTDOWN clears the raw input in filter and the error and alert stacks in
// imap. The main thread sets these pointers after MINIT and joins all workers
// before MSHUTDOWN.
static const zend_module_entry *worker_modules[2];

static void rapira_modules_request(bool startup) {
    for (size_t i = 0; i < sizeof(worker_modules) / sizeof(worker_modules[0]);
         i++) {
        const zend_module_entry *module = worker_modules[i];
        if (!module) {
            continue;
        }
        if (startup && module->request_startup_func) {
            // An RINIT failure is fatal in php-src, because
            // zend_activate_modules calls exit(1).
            if (module->request_startup_func(
                    module->type, module->module_number) == FAILURE) {
                zend_error(E_WARNING, "request_startup() for %s module failed",
                           module->name);
                zend_bailout();
            }
        } else if (!startup && module->request_shutdown_func) {
            module->request_shutdown_func(module->type, module->module_number);
        }
    }
}

// Closes only the frames above base, because end_all() would also close the
// resident frames.
static void rapira_observer_end_to(zend_execute_data *base) {
    if (!ZEND_OBSERVER_ENABLED) {
        return;
    }
    zend_execute_data *orig = EG(current_execute_data);
    while (EG(current_observed_frame) && EG(current_observed_frame) != base) {
        EG(current_execute_data) = EG(current_observed_frame);
        zend_observer_fcall_end_prechecked(EG(current_observed_frame), NULL);
    }
    EG(current_execute_data) = orig;
}

// Resets the per-request state as php_request_startup() does, because the
// worker path skips that function.
static void rapira_request_init(void) {
    PG(connection_status) = PHP_CONNECTION_NORMAL;
    PG(header_is_being_sent) = 0;
    // A fatal error can leave these flags set, which breaks later URL opens and
    // error logging.
    PG(in_error_log) = false;
    PG(in_user_include) = false;

    // Reuse the timer signal handler that php_request_startup installed for
    // this cycle.
    rapira_receive_timed();

    if (PG(expose_php)) {
        // php_version() is the PHP_VERSION of the loaded libphp, which can be
        // another patch release than the build headers (main/php_main.h).
        char line[128];
        int len =
            slprintf(line, sizeof(line), "X-Powered-By: PHP/%s", php_version());
        sapi_add_header(line, len, 1);
    }

    // From PHP 8.6, output_handler is a zend_string*, and an empty value is
    // NULL (php-src e0221be8).
#if PHP_VERSION_ID >= 80600
    if (PG(output_handler)) {
        zval oh;
        ZVAL_STR_COPY(&oh, PG(output_handler));
#else
    if (PG(output_handler) && PG(output_handler)[0]) {
        zval oh;
        ZVAL_STRING(&oh, PG(output_handler));
#endif
        php_output_start_user(&oh, 0, PHP_OUTPUT_HANDLER_STDFLAGS);
        zval_ptr_dtor(&oh);
    } else if (PG(output_buffering)) {
        php_output_start_user(
            NULL, PG(output_buffering) > 1 ? PG(output_buffering) : 0,
            PHP_OUTPUT_HANDLER_STDFLAGS);
    } else if (PG(implicit_flush)) {
        php_output_set_implicit_flush(1);
    }
}

// php_hash_environment re-arms CG(auto_globals) per request; the per-unit path
// skips it.
static void rapira_activate_auto_globals(void) {
    zend_auto_global *auto_global = NULL;
    zend_string *_env = ZSTR_KNOWN(ZEND_STR_AUTOGLOBAL_ENV);

    // Skip $_ENV, because its create callback destroys the array before it
    // checks variables_order.
    ZEND_HASH_MAP_FOREACH_PTR(CG(auto_globals), auto_global) {
        if (auto_global->name == _env) {
            continue;
        }
        auto_global->armed =
            ((auto_global->jit || auto_global->auto_global_callback) != 0);
    }
    ZEND_HASH_FOREACH_END();

    // Rebuild callback-backed superglobals now; a false return clears armed.
    ZEND_HASH_MAP_FOREACH_PTR(CG(auto_globals), auto_global) {
        if (auto_global->name == _env) {
            continue;
        }
        if (auto_global->auto_global_callback) {
            auto_global->armed =
                auto_global->auto_global_callback(auto_global->name);
        }
    }
    ZEND_HASH_FOREACH_END();
}

#ifdef HAVE_PHP_SESSION
// A bailout of a save handler must reach the catch of the caller, so this
// function has no zend_try.
static void rapira_reset_session(void) {
    if (PS(session_status) == php_session_active) {
        php_session_flush(true); // Write and close the active session.
    }
    if (!Z_ISUNDEF(PS(http_session_vars))) {
        zval_ptr_dtor(&PS(http_session_vars));
        ZVAL_UNDEF(&PS(http_session_vars));
    }
    if (PS(mod_data) || PS(mod_user_implemented)) {
        PS(mod)->s_close(&PS(mod_data));
    }
    if (PS(id)) {
        zend_string_release_ex(PS(id), false);
        PS(id) = NULL;
    }
    if (PS(session_vars)) {
        zend_string_release_ex(PS(session_vars), false);
        PS(session_vars) = NULL;
    }
    if (PS(session_started_filename)) {
        zend_string_release(PS(session_started_filename));
        PS(session_started_filename) = NULL;
        PS(session_started_lineno) = 0;
    }
    PS(session_status) =
        (PS(mod) && PS(serializer)) ? php_session_none : php_session_disabled;
    // php_rinit_session_globals() resets these per request, and the worker path
    // skips RINIT.
    PS(mod_user_is_open) = false;
    PS(in_save_handler) = false;
    PS(set_handler) = false;
    // A cookie-sourced id clears it (session.c:1564) and only RINIT restores
    // it.
    PS(define_sid) = true;
}
#else
static void rapira_reset_session(void) {}
#endif

static void rapira_reset_super_global(void) {
    zval *files = &PG(http_globals)[TRACK_VARS_FILES];
    zval_ptr_dtor(files);
    ZVAL_UNDEF(files);
    // $_SESSION may be IS_INDIRECT; only _del_ind follows the indirection.
    zend_hash_str_del_ind(&EG(symbol_table), "_SESSION",
                          sizeof("_SESSION") - 1);
}

// A pending throw is uncaught. With call_handler, the user exception handler
// gets it first. Without call_handler, or when the throw stays pending, it
// becomes the fatal record. Returns true for the record. In PHP 8.4 and later,
// exit() and die() are not bailouts. They land in EG(exception), and this
// function clears them.
static bool rapira_report_uncaught(bool call_handler) {
    if (!EG(exception)) {
        return false;
    }
    if (zend_is_unwind_exit(EG(exception)) ||
        zend_is_graceful_exit(EG(exception))) {
        zend_clear_exception();
        return false;
    }
    if (call_handler) {
        zend_try_exception_handler();
        if (!EG(exception)) {
            return false;
        }
    }
    // The Throwable path uses E_DONT_BAIL and releases the object. Clear
    // rapira_in_handler so display_errors output on an aborted client does not
    // inject UnwindExit after EG(exception) is cleared.
    bool was_in_handler = rapira_in_handler;
    rapira_in_handler = false;
    zend_exception_error(EG(exception), E_ERROR);
    rapira_in_handler = was_in_handler;
    return true;
}

int rapira_run_handler(zend_fcall_info *fci, zend_fcall_info_cache *fcc) {
    int outcome = RAPIRA_OK;
    zval retval;
    ZVAL_UNDEF(&retval);
    // fci does not outlive this frame.
    // cppcheck-suppress autoVariables
    fci->retval = &retval;

    zend_execute_data *observed_base = EG(current_observed_frame);
    rapira_in_handler = true;
    RAPIRA_GUARD(
        {
            zend_call_function(fci, fcc);
            zval_ptr_dtor(&retval);
        },
        outcome, observed_base);

    // The guard catches a bailout from the user exception handler.
    RAPIRA_GUARD(
        if (rapira_report_uncaught(true)) { outcome = RAPIRA_THROW; }, outcome,
        observed_base);

    // A destructor sweep per unit would run __destruct on live objects.
    php_call_shutdown_functions();
    rapira_timer_leave_rust_nobail();
    rapira_observer_end_to(observed_base);
    // The internal frame of handle_request is live, so zend_call_function
    // leaves a throw of a shutdown function pending (Zend/zend_execute_API.c).
    RAPIRA_GUARD(
        if (rapira_report_uncaught(true)) { outcome = RAPIRA_THROW; }, outcome,
        observed_base);
    // The table release frees closure captures, which can run __destruct.
    php_free_shutdown_functions();
    rapira_timer_leave_rust_nobail();
    rapira_observer_end_to(observed_base);

    // This must follow every step that runs app code, or the exception is
    // thrown again later. The release can run a __destruct that bails out.
    RAPIRA_GUARD(
        if (EG(exception)) { zend_clear_exception(); }, outcome, observed_base);

    // _zend_bailout and php_error_cb (E_UNWIND) can leave gc_protect set.
    gc_protect(false);
    rapira_timer_clear_deferred();
    rapira_in_handler = false;

    // _zend_bailout (Zend/zend.c) and php_error_cb for E_UNWIND (main/main.c)
    // set this mid-request. rapira_request_activate clears it per unit.
    if (CG(unclean_shutdown)) {
        outcome = RAPIRA_BAILOUT;
        rapira_observer_end_to(observed_base);
    }
    return outcome;
}

int rapira_request_activate(void) {
    int outcome = RAPIRA_OK;
    zend_execute_data *observed_base = EG(current_observed_frame);
    // init_compiler clears this per cycle (zend_compile.c:461), not per unit.
    CG(unclean_shutdown) = false;
    RAPIRA_GUARD(
        {
            php_output_activate();
            sapi_activate();
            if (!CG(unclean_shutdown)) {
                rapira_modules_request(true);
            }
            if (!CG(unclean_shutdown)) {
                rapira_request_init();
            }
            if (!CG(unclean_shutdown)) {
                rapira_reset_super_global();
            }
            if (!CG(unclean_shutdown)) {
                rapira_activate_auto_globals();
            }
        },
        outcome, observed_base);

    if (CG(unclean_shutdown)) {
        outcome = RAPIRA_BAILOUT;
        rapira_observer_end_to(observed_base);
        gc_protect(false);
    }

    return outcome;
}

// sapi_activate resets the slot with no release (SAPI.c), so it leaks per unit.
static void rapira_release_header_callback(void) {
#if PHP_VERSION_ID >= 80600
    if (ZEND_FCC_INITIALIZED(SG(send_header_fcc))) {
        zend_fcc_dtor(
            &SG(send_header_fcc)); // Self-resets to empty_fcall_info_cache.
    }
#else
    if (!Z_ISUNDEF(SG(callback_func))) {
        zval_ptr_dtor(&SG(callback_func));
        ZVAL_UNDEF(&SG(callback_func));
    }
#endif
}

// The per-request SAPI teardown (main/main.c:1985,2002,2031).
int rapira_request_teardown(void) {
    int outcome = RAPIRA_OK;
    // The VM pops the stack when handle_request returns, so close frames here.
    zend_execute_data *observed_base = EG(current_observed_frame);

    // The output is complete, so publish the response before the module and
    // SAPI teardown. One try covers both calls. After a flush bailout the head
    // stays unsent, and the seal commits the 500 head.
    rapira_finishing = true;
    RAPIRA_GUARD(
        {
            php_output_end_all();
            if (!EG(exception)) {
                php_header();
            }
        },
        outcome, observed_base);
    bool failed = rapira_flush_failed();
    rapira_finishing = false;
    // The session write comes before the response, because a store without a
    // lock serves the old session to a request that starts when the response
    // arrives.
    RAPIRA_GUARD(rapira_reset_session(), outcome, observed_base);
    rapira_finish_response_nobail(failed || outcome == RAPIRA_BAILOUT ||
                                  CG(unclean_shutdown));
    // The internal frame of handle_request is live, so a throw of the
    // teardown flush or of the save handler stays pending. It gets only the
    // fatal record. The record comes after the seal, so it does not cut a
    // streamed body. The user exception handler does not run, because it
    // could start a session after the session reset.
    RAPIRA_GUARD(
        if (rapira_report_uncaught(false) && outcome == RAPIRA_OK) {
            outcome = RAPIRA_THROW;
        },
        outcome, observed_base);
    RAPIRA_GUARD(rapira_modules_request(false), outcome, observed_base);
    RAPIRA_GUARD(php_output_deactivate(), outcome, observed_base);
    RAPIRA_GUARD(rapira_release_header_callback(), outcome, observed_base);
    if (SG(request_info).request_body) {
        RAPIRA_GUARD(rapira_release_body(), outcome, observed_base);
    }
    RAPIRA_GUARD(sapi_deactivate(), outcome, observed_base);

    // sapi_deactivate_module frees current_user and content_type_dup without
    // clearing the pointers on PHP 8.4 and 8.5 (main/SAPI.c). Clear both
    // immediately so the exception block below and cycle-end sapi_deactivate
    // cannot free them a second time.
    SG(request_info).current_user = NULL;
    SG(request_info).content_type_dup = NULL;

    // The teardown can run __destruct, and a pending throw would reach the next
    // unit. The release can run a __destruct that bails out or opens input.
    if (EG(exception)) {
        RAPIRA_GUARD(
            {
                zend_clear_exception();
                rapira_release_body();
                if (SG(request_info).content_type_dup) {
                    efree(SG(request_info).content_type_dup);
                    SG(request_info).content_type_dup = NULL;
                }
            },
            outcome, observed_base);
    }

    // Reset gc_protect because _zend_bailout and php_error_cb (E_UNWIND) leave
    // it set.
    gc_protect(false);
    rapira_timer_clear_deferred();
    rapira_finishing = false;

    // Clear both pointers again in case a destructor in the exception block
    // repopulated them.
    SG(request_info).current_user = NULL;
    SG(request_info).content_type_dup = NULL;

    if (CG(unclean_shutdown)) {
        outcome = RAPIRA_BAILOUT;
        rapira_observer_end_to(observed_base);
    }

    return outcome;
}

// A last error that stays set keeps objects alive and fails the assertion in
// core_globals_dtor (main.c:2102).
void rapira_clear_last_error(void) {
    if (PG(last_error_message)) {
        PG(last_error_type) = 0;
        PG(last_error_lineno) = 0;
        zend_string_release(PG(last_error_message));
        PG(last_error_message) = NULL;

        if (PG(last_error_file)) {
            zend_string_release(PG(last_error_file));
            PG(last_error_file) = NULL;
        }
    }
#if PHP_VERSION_ID >= 80500
    // The captured trace keeps request objects alive, and only
    // shutdown_executor frees it. The dtor is valid only inside a live request.
    // After php_request_shutdown, rapira_request_shutdown clears the stale zval
    // without a dtor.
    zend_try {
        zval_ptr_dtor(&EG(last_fatal_error_backtrace));
        ZVAL_UNDEF(&EG(last_fatal_error_backtrace));
    }
    zend_catch { ZVAL_UNDEF(&EG(last_fatal_error_backtrace)); }
    zend_end_try();
#endif
}

// Start TSRM before Zend signal handling and SAPI startup.
// https://github.com/php/php-src/blob/php-8.6.0/sapi/embed/php_embed.c#L167-L186
bool rapira_process_init(int expected_threads, bool disable_timeouts) {
    rapira_timer_init_process(disable_timeouts);
    if (!php_tsrm_startup_ex(expected_threads)) {
        return false;
    }
#ifdef ZEND_SIGNALS
    zend_signal_startup();
#endif
    return true;
}

static void (*rapira_orig_error_cb)(int type, zend_string *error_filename,
                                    const uint32_t error_lineno,
                                    zend_string *message) = NULL;
ZEND_TLS bool rapira_had_fatal = false;

static void rapira_error_cb(int type, zend_string *error_filename,
                            const uint32_t error_lineno, zend_string *message) {
    if ((type & E_FATAL_ERRORS) != 0) {
        rapira_had_fatal = true;
    }
    rapira_orig_error_cb(type, error_filename, error_lineno, message);
}

void rapira_clear_had_fatal(void) { rapira_had_fatal = false; }

bool rapira_take_had_fatal(void) {
    bool fatal = rapira_had_fatal;
    rapira_had_fatal = false;
    return fatal;
}

// Only the thread that started TSRM can shut it down.
// https://github.com/php/php-src/blob/php-8.6.0/TSRM/TSRM.c#L194-L206
void rapira_process_shutdown(void) {
    if (zend_error_cb == rapira_error_cb && rapira_orig_error_cb != NULL) {
        zend_error_cb = rapira_orig_error_cb;
    }
    php_module_shutdown();
    rapira_orig_error_cb = NULL;
    worker_modules[0] = NULL;
    worker_modules[1] = NULL;
    sapi_shutdown();
    tsrm_shutdown();
}

void rapira_install_request_hooks(void) {
    if (!rapira_cli_mode) {
        worker_modules[0] =
            zend_hash_str_find_ptr(&module_registry, ZEND_STRL("filter"));
        worker_modules[1] =
            zend_hash_str_find_ptr(&module_registry, ZEND_STRL("imap"));
    }
    rapira_body_install_hooks(rapira_cli_mode);
    if (rapira_orig_error_cb == NULL && zend_error_cb != rapira_error_cb) {
        rapira_orig_error_cb = zend_error_cb;
        zend_error_cb = rapira_error_cb;
    }
#if PHP_VERSION_ID >= 80500
    rapira_vfs_install_opcache_hooks();
#endif
}

// The ZTS thread constructor copies the ini entries and initializes the stack
// limit and the timer.
// https://github.com/php/php-src/blob/php-8.6.0/Zend/zend.c#L883-L891
void rapira_thread_start(int mode, const rapira_plugin *plugin,
                         const char *name, size_t name_len, bool cpu_clock) {
    (void)ts_resource(0);
    rapira_set_dispatcher(mode, plugin, name, name_len);
    rapira_timer_init_thread(cpu_clock);
    rapira_body_thread_init();
}

void rapira_thread_end(void) {
#if PHP_VERSION_ID < 80700
    // PHP 8.4 to 8.6 destroy only the lists still in TSRM at module shutdown.
    // PHP 8.7 destroys the list in ts_free_thread().
    // https://github.com/php/php-src/commit/0a98b97933070124575e12c0bbdfd18371e5def9
    dtor_func_t destructor = EG(persistent_list).pDestructor;
    volatile bool completed = false;
    do {
        zend_try {
            zend_hash_graceful_reverse_destroy(&EG(persistent_list));
            completed = true;
        }
        zend_end_try();
    } while (!completed);
    zend_hash_init(&EG(persistent_list), 8, NULL, destructor, true);
#endif
    ts_free_thread();
}

// Boot-registered shutdown functions run once, at cycle end.
ZEND_TLS HashTable *rapira_boot_shutdown_functions = NULL;

void rapira_stash_boot_shutdown_functions(void) {
    rapira_boot_shutdown_functions = BG(user_shutdown_function_names);
    BG(user_shutdown_function_names) = NULL;
}

static void rapira_restore_boot_shutdown_functions(void) {
    HashTable *boot = rapira_boot_shutdown_functions;
    if (!boot) {
        return;
    }
    rapira_boot_shutdown_functions = NULL;

    HashTable *late = BG(user_shutdown_function_names);
    if (late) {
        zend_string *key = NULL;
        zval *entry = NULL;
        ZEND_HASH_FOREACH_STR_KEY_VAL(late, key, entry) {
            // Only register_user_shutdown_function() uses a name as the key
            // (ext/session). The PHP function register_shutdown_function()
            // appends with a numeric key.
            if (key) {
                zend_hash_update(boot, key, entry);
            } else {
                zend_hash_next_index_insert(boot, entry);
            }
        }
        ZEND_HASH_FOREACH_END();
        late->pDestructor = NULL;
        php_free_shutdown_functions();
    }
    BG(user_shutdown_function_names) = boot;
}

// The retry is safe, because end_all sets EG(current_observed_frame) to NULL
// (zend_observer.c:322).
int rapira_request_shutdown(void) {
    volatile int bailed = RAPIRA_OK;
    rapira_timer_reset_before_shutdown();
    rapira_finishing = false;
#ifdef HAVE_PHP_SESSION
    // Left set, it makes RSHUTDOWN skip the handler's close() (mod_user.c:29).
    PS(in_save_handler) = false;
#endif
    // The restore is inside the try, because its hash inserts allocate, and a
    // bailout with no jump target set is exit(-1) (zend.c:1258).
    zend_try {
        rapira_restore_boot_shutdown_functions();
        php_request_shutdown(NULL);
    }
    zend_catch {
        bailed = RAPIRA_BAILOUT;
        zend_try { php_request_shutdown(NULL); }
        zend_end_try();
    }
    zend_end_try();
    rapira_timer_reset_after_shutdown();
    rapira_finishing = false;
    // The putenv() writes end with the PHP request, after every RSHUTDOWN.
    rapira_rs_env_clear();
    rapira_dispatcher_forget();
    for (size_t i = 0; i < rapira_plugin_count; i++) {
        if (rapira_plugins[i].forget != NULL) {
            rapira_plugins[i].forget();
        }
    }
#if PHP_VERSION_ID >= 80500
    // Fast shutdown skips the backtrace release (zend_execute_API.c:282,309)
    // and the arena free reclaimed it; drop the stale zval without a dtor.
    ZVAL_UNDEF(&EG(last_fatal_error_backtrace));
#endif
    // sapi_deactivate_module frees content_type_dup and keeps the pointer, and
    // sapi_activate clears it only for a request with a server context
    // (main/SAPI.c). The next request can be one with no client.
    SG(request_info).content_type_dup = NULL;
    return bailed;
}

static void rapira_cli_register_stdio_constant(const char *name,
                                               size_t name_len, const char *uri,
                                               const char *mode) {
    php_stream *stream = php_stream_open_wrapper_ex(uri, mode, 0, NULL, NULL);
    if (stream == NULL) {
        return;
    }
    zend_constant c = {0};
    php_stream_to_zval(stream, &c.value);
    c.name = zend_string_init_interned(name, name_len, 0);
    zend_register_constant(&c);
}

static void rapira_cli_register_stdio_constants(void) {
    rapira_cli_register_stdio_constant(ZEND_STRL("STDIN"), "php://stdin", "rb");
    rapira_cli_register_stdio_constant(ZEND_STRL("STDOUT"), "php://stdout",
                                       "wb");
    rapira_cli_register_stdio_constant(ZEND_STRL("STDERR"), "php://stderr",
                                       "wb");
}

// Zend takes ownership of fp before it allocates the filename. Keep the
// handle in the caller so it stays valid after a bailout.
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/Zend/zend_stream.c#L62-L67
static void rapira_cli_run(zend_file_handle *fh, FILE *fp, const char *path) {
    zend_try {
        zend_stream_init_fp(fh, fp, path);
        fh->primary_script = true;
        rapira_cli_register_stdio_constants();
        (void)php_execute_script(fh);
    }
    zend_end_try();
}

bool rapira_cli_execute_script(const char *script_path) {
    SG(options) |= SAPI_OPTION_NO_CHDIR;
    FILE *fp = VCWD_FOPEN(script_path, "rb");
    if (fp == NULL) {
        (void)dprintf(STDERR_FILENO, "Could not open input file: %s\n",
                      script_path);
        return false;
    }
    CG(skip_shebang) = 1;
    PG(during_request_startup) = 0;
    zend_file_handle fh = {0};
    rapira_cli_run(&fh, fp, script_path);
    zend_destroy_file_handle(&fh);
    return true;
}
