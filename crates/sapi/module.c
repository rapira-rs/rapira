#include "rapira_sapi.h"

#if PHP_VERSION_ID < 80700
#include <Zend/zend_atomic.h>
#include <main/php_content_types.h>
#else
#include <stdatomic.h>
#endif
#include <fcntl.h>
#include <main/php_network.h>
#include <time.h>
#include <unistd.h>
#ifdef __linux__
#include <sys/syscall.h>
#endif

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
        // without this check it would flush the app ob buffers into the log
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
            // a RINIT failure is fatal in php-src, because
            // zend_activate_modules calls exit(1)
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

// The per-unit time budget (>= 0), or -1 when it is not captured.
// set_time_limit() rewrites EG(timeout_seconds) directly.
ZEND_TLS zend_long rapira_unit_timeout = -1;
// True when the kernel execution timer is currently armed.
ZEND_TLS bool rapira_timer_armed = false;
// Coarse monotonic timestamp (ms) when the kernel timer was last armed.
ZEND_TLS int64_t rapira_timer_armed_ms = 0;

// Deferred timer resume state held while Rust frames are active on the stack.
enum {
    RAPIRA_RESUME_NONE = 0,
    RAPIRA_RESUME_SAVED = 1,
    RAPIRA_RESUME_NS = 2,
    RAPIRA_RESUME_EXPIRED = 3,
};

typedef struct {
    int mode;
    rapira_timer saved;
    uint64_t remaining_ns;
} rapira_timer_pending_t;

ZEND_TLS bool rapira_timer_defer = false;
ZEND_TLS rapira_timer_pending_t rapira_timer_pending = {0};
// True while PHP_RSHUTDOWN_FUNCTION(rapira) runs after php_request_shutdown()
// called zend_unset_timeout() (main/main.c:1993), which disarms the kernel
// timer while leaving EG(timeout_seconds) intact for the next request.
ZEND_TLS bool rapira_timer_rshutdown = false;

void rapira_timer_clear_deferred(void) {
    rapira_timer_defer = false;
    rapira_timer_pending.mode = RAPIRA_RESUME_NONE;
}

void rapira_timer_set_rshutdown(bool active) {
    rapira_timer_rshutdown = active;
}

bool rapira_timed_out(void) {
#if PHP_VERSION_ID >= 80700
    return atomic_load(&EG(timed_out));
#else
    return zend_atomic_bool_load_ex(&EG(timed_out));
#endif
}

static int64_t rapira_coarse_ms(void) {
    struct timespec ts;
#ifdef CLOCK_MONOTONIC_COARSE
    if (clock_gettime(CLOCK_MONOTONIC_COARSE, &ts) == 0) {
        return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
    }
#endif
    if (clock_gettime(CLOCK_MONOTONIC, &ts) == 0) {
        return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
    }
    return 0;
}

static void rapira_capture_unit_timeout(void) {
    if (rapira_unit_timeout < 0) {
        zend_long limit = EG(timeout_seconds);
        rapira_unit_timeout = limit > 0 ? limit : 0;
    }
}

// zend_unset_timeout does not stop the timer when EG(timeout_seconds) is 0, so
// stop the timer before this function sets the field to 0. Leave EG(timed_out)
// untouched when a timeout is already pending.
void rapira_receive_untimed(void) {
    if (rapira_timed_out()) {
        return;
    }
    rapira_timer_pending.mode = RAPIRA_RESUME_NONE;
    rapira_capture_unit_timeout();
    if (rapira_timer_armed || EG(timeout_seconds) != 0) {
        zend_unset_timeout();
        EG(timeout_seconds) = 0;
        rapira_timer_armed = false;
    }
}

static void rapira_arm_timeout(zend_long limit) {
    if (limit <= 0) {
        return;
    }
    rapira_timer_pending.mode = RAPIRA_RESUME_NONE;
    // Skip redundant timer_settime() calls until at least 1% of the budget
    // (capped at 100 ms) has elapsed, avoiding kernel sighand->siglock
    // contention across worker threads on fast requests.
    int64_t now_ms = rapira_coarse_ms();
    int64_t rearm_ms = limit > 10 ? 100 : limit * 10;
    if (rapira_timer_armed && EG(timeout_seconds) == limit &&
        (now_ms - rapira_timer_armed_ms) < rearm_ms) {
        return;
    }
    zend_set_timeout(limit, false);
    rapira_timer_armed = true;
    rapira_timer_armed_ms = now_ms;
}

// zend_set_timeout sets EG(timeout_seconds) itself (zend_execute_API.c) and
// clears EG(timed_out), so do not call it when a timeout is already pending.
// Callers: receive() on an active 0 -> 1 transition, and rapira_request_init
// for each worker-mode unit.
void rapira_receive_timed(void) {
    if (rapira_timed_out()) {
        return;
    }
    rapira_capture_unit_timeout();
    if (rapira_unit_timeout == 0) {
        rapira_receive_untimed();
        return;
    }
    rapira_arm_timeout(rapira_unit_timeout);
}

static bool rapira_timeouts_disabled;

// Refreshes the kernel timer on multi-unit progress without overwriting a live
// set_time_limit() change or touching EG(timed_out).
void rapira_extend_timeout(void) {
    if (rapira_timed_out()) {
        return;
    }
    rapira_timer_pending.mode = RAPIRA_RESUME_NONE;
    zend_long limit = EG(timeout_seconds);
    if (limit <= 0) {
        return;
    }
    int64_t now_ms = rapira_coarse_ms();
    int64_t rearm_ms = limit > 10 ? 100 : limit * 10;
    if (rapira_timer_armed && (now_ms - rapira_timer_armed_ms) < rearm_ms) {
        return;
    }
#ifdef ZEND_MAX_EXECUTION_TIMERS
    if (!EG(pid)) {
        return;
    }
    struct itimerspec spec = {0};
    spec.it_value.tv_sec = (time_t)limit;
    if (timer_settime(EG(max_execution_timer_timer), 0, &spec, NULL) == 0) {
        rapira_timer_armed = true;
        rapira_timer_armed_ms = now_ms;
    }
#elifdef HAVE_SETITIMER
    if (rapira_timeouts_disabled) {
        return;
    }
    struct itimerval val = {0};
    val.it_value.tv_sec = (time_t)limit;
    if (setitimer(RAPIRA_ZEND_ITIMER, &val, NULL) == 0) {
        rapira_timer_armed = true;
        rapira_timer_armed_ms = now_ms;
    }
#endif
}

void rapira_mark_timed_out(void) {
#if PHP_VERSION_ID >= 80700
    atomic_store(&EG(timed_out), true);
    atomic_store(&EG(vm_interrupt), true);
#else
    zend_atomic_bool_store_ex(&EG(timed_out), true);
    zend_atomic_bool_store_ex(&EG(vm_interrupt), true);
#endif
    if (rapira_timer_defer) {
        rapira_timer_pending.mode = RAPIRA_RESUME_EXPIRED;
    }
}

static void rapira_timer_from_ns(uint64_t remaining_ns, rapira_timer *out) {
    memset(out, 0, sizeof(*out));
#ifdef ZEND_MAX_EXECUTION_TIMERS
    out->it_value.tv_sec = (time_t)(remaining_ns / 1000000000ULL);
    out->it_value.tv_nsec = (long)(remaining_ns % 1000000000ULL);
#elifdef HAVE_SETITIMER
    uint64_t usec =
        remaining_ns / 1000ULL + (remaining_ns % 1000ULL != 0 ? 1ULL : 0ULL);
    if (usec == 0 && remaining_ns > 0) {
        usec = 1;
    }
    out->it_value.tv_sec = (time_t)(usec / 1000000ULL);
    out->it_value.tv_usec = (suseconds_t)(usec % 1000000ULL);
#else
    (void)remaining_ns;
#endif
}

int rapira_timer_pause(rapira_timer *saved) {
    // Pausing an execution timer from Rust requires a deferred C scope so
    // resuming or expiring the timer happens only after Rust returns to C.
    if (!rapira_timer_defer) {
        abort();
    }
    if (rapira_timer_rshutdown) {
        return RAPIRA_TIMER_UNARMED;
    }
    if (rapira_timer_pending.mode != RAPIRA_RESUME_NONE) {
        int mode = rapira_timer_pending.mode;
        rapira_timer_pending.mode = RAPIRA_RESUME_NONE;
        if (mode == RAPIRA_RESUME_EXPIRED) {
            rapira_mark_timed_out();
            return RAPIRA_TIMER_EXPIRED;
        }
        if (mode == RAPIRA_RESUME_SAVED) {
            *saved = rapira_timer_pending.saved;
            return RAPIRA_TIMER_PAUSED;
        }
        if (mode == RAPIRA_RESUME_NS) {
            rapira_timer_from_ns(rapira_timer_pending.remaining_ns, saved);
            return RAPIRA_TIMER_PAUSED;
        }
    }
#ifdef ZEND_MAX_EXECUTION_TIMERS
    // zend_max_execution_timer_settime uses the same check for a missing timer.
    if (!EG(pid) || EG(timeout_seconds) <= 0) {
        return RAPIRA_TIMER_UNARMED;
    }
    // Leave an expired timer unchanged. Linux can discard its pending signal if
    // the timer changes.
    // https://github.com/torvalds/linux/blob/v7.3/kernel/time/posix-timers.c#L305-L311
    struct itimerspec now = {0};
    if (timer_gettime(EG(max_execution_timer_timer), &now) != 0) {
        rapira_timer_armed = false;
        return RAPIRA_TIMER_UNARMED;
    }
    if (now.it_value.tv_sec == 0 && now.it_value.tv_nsec == 0) {
        rapira_timer_armed = false;
        rapira_mark_timed_out();
        return RAPIRA_TIMER_EXPIRED;
    }
    struct itimerspec off = {0};
    if (timer_settime(EG(max_execution_timer_timer), 0, &off, saved) != 0) {
        rapira_timer_armed = false;
        return RAPIRA_TIMER_UNARMED;
    }
    if (saved->it_value.tv_sec == 0 && saved->it_value.tv_nsec == 0) {
        rapira_timer_armed = false;
        rapira_mark_timed_out();
        return RAPIRA_TIMER_EXPIRED;
    }
    rapira_timer_armed = false;
    return RAPIRA_TIMER_PAUSED;
#elifdef HAVE_SETITIMER
    if (rapira_timeouts_disabled || EG(timeout_seconds) <= 0) {
        return RAPIRA_TIMER_UNARMED;
    }
    // One call reads and stops the timer.
    // https://man7.org/linux/man-pages/man2/setitimer.2.html
    struct itimerval off = {0};
    if (setitimer(RAPIRA_ZEND_ITIMER, &off, saved) != 0) {
        rapira_timer_armed = false;
        return RAPIRA_TIMER_UNARMED;
    }
    if (saved->it_value.tv_sec == 0 && saved->it_value.tv_usec == 0) {
        rapira_timer_armed = false;
        rapira_mark_timed_out();
        return RAPIRA_TIMER_EXPIRED;
    }
    rapira_timer_armed = false;
    return RAPIRA_TIMER_PAUSED;
#else
    (void)saved;
    return RAPIRA_TIMER_UNARMED;
#endif
}

static void rapira_timer_resume(const rapira_timer *saved) {
    // Force the next unit to re-arm its full budget after a paused write.
    rapira_timer_armed = false;
#ifdef ZEND_MAX_EXECUTION_TIMERS
    timer_settime(EG(max_execution_timer_timer), 0, saved, NULL);
#elifdef HAVE_SETITIMER
    setitimer(RAPIRA_ZEND_ITIMER, saved, NULL);
#else
    (void)saved;
#endif
}

uint64_t rapira_timer_remaining_ns(const rapira_timer *saved) {
#ifdef ZEND_MAX_EXECUTION_TIMERS
    if (saved->it_value.tv_sec < 0 || saved->it_value.tv_nsec < 0) {
        return 0;
    }
    return (uint64_t)saved->it_value.tv_sec * 1000000000ULL +
           (uint64_t)saved->it_value.tv_nsec;
#elifdef HAVE_SETITIMER
    if (saved->it_value.tv_sec < 0 || saved->it_value.tv_usec < 0) {
        return 0;
    }
    return (uint64_t)saved->it_value.tv_sec * 1000000000ULL +
           (uint64_t)saved->it_value.tv_usec * 1000ULL;
#else
    (void)saved;
    return 0;
#endif
}

static void rapira_timer_resume_ns(uint64_t remaining_ns) {
    rapira_timer_armed = false;
    if (remaining_ns == 0) {
        return;
    }
    rapira_timer val;
    rapira_timer_from_ns(remaining_ns, &val);
#ifdef ZEND_MAX_EXECUTION_TIMERS
    timer_settime(EG(max_execution_timer_timer), 0, &val, NULL);
#elifdef HAVE_SETITIMER
    setitimer(RAPIRA_ZEND_ITIMER, &val, NULL);
#else
    (void)val;
#endif
}

bool rapira_timer_enter_rust(void) {
    bool prev = rapira_timer_defer;
    rapira_timer_defer = true;
    return prev;
}

static void rapira_timer_leave_rust_inner(bool prev, bool allow_bail) {
    if (prev) {
        return;
    }
    rapira_timer_defer = false;
    rapira_timer_pending_t pending = rapira_timer_pending;
    rapira_timer_pending.mode = RAPIRA_RESUME_NONE;
    switch (pending.mode) {
    case RAPIRA_RESUME_SAVED:
        rapira_timer_resume(&pending.saved);
        break;
    case RAPIRA_RESUME_NS:
        rapira_timer_resume_ns(pending.remaining_ns);
        break;
    case RAPIRA_RESUME_EXPIRED:
        if (allow_bail) {
            if (EG(exception)) {
                zend_clear_exception();
            }
            zend_timeout();
        }
        break;
    default:
        break;
    }
}

void rapira_timer_leave_rust(bool prev) {
    rapira_timer_leave_rust_inner(prev, true);
}

// Leaves the Rust FFI scope without calling zend_timeout(). Use in RSHUTDOWN,
// zend_catch, and teardown paths that must not bail out uncaught.
static void rapira_timer_leave_rust_nobail(void) {
    rapira_timer_leave_rust_inner(false, false);
}

void rapira_finish_response_nobail(bool flush_failed) {
    // RSHUTDOWN runs after php_request_shutdown() disarms the execution timer.
    // Clear stale deferred state only in RSHUTDOWN so a bailout inside
    // rapira_finish_request() restores its paused timer before re-throwing.
    if (rapira_timer_rshutdown) {
        rapira_timer_clear_deferred();
    }
    (void)rapira_timer_enter_rust();
    rapira_rs_finish_response(flush_failed);
    rapira_timer_leave_rust_nobail();
}

void rapira_timer_finish_saved(const rapira_timer *saved) {
    // Kernel execution timers must never be re-armed inside a live Rust frame.
    if (!rapira_timer_defer) {
        abort();
    }
    rapira_timer_pending.mode = RAPIRA_RESUME_SAVED;
    rapira_timer_pending.saved = *saved;
}

void rapira_timer_finish_ns(uint64_t remaining_ns) {
    if (!rapira_timer_defer) {
        abort();
    }
    if (remaining_ns == 0) {
        rapira_mark_timed_out();
        return;
    }
    rapira_timer_pending.mode = RAPIRA_RESUME_NS;
    rapira_timer_pending.remaining_ns = remaining_ns;
}

#if defined(ZEND_MAX_EXECUTION_TIMERS) && defined(__linux__)
// glibc has no name for this field.
// https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_max_execution_timer.c#L36-L40
#ifndef sigev_notify_thread_id
#define sigev_notify_thread_id _sigev_un._tid
#endif
#endif

// True when the pool of this thread sets execution_clock to cpu.
ZEND_TLS bool rapira_cpu_clock = false;
// True when the current request actually installed a thread CPU-time timer.
ZEND_TLS bool rapira_cpu_timer_active = false;

bool rapira_is_cpu_clock(void) {
#if !defined(ZEND_MAX_EXECUTION_TIMERS) && defined(HAVE_SETITIMER) &&          \
    defined(ITIMER_PROF)
    if (RAPIRA_ZEND_ITIMER == ITIMER_PROF) {
        return true;
    }
#endif
    return rapira_cpu_timer_active;
}

// Zend creates the execution timer of this thread on a wall clock in each
// request startup.
// https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_max_execution_timer.c#L49-L85
// For a pool with the cpu clock, this function moves the timer to the CPU clock
// of the thread. https://man7.org/linux/man-pages/man2/timer_create.2.html
void rapira_timer_use_cpu_clock(void) {
    rapira_cpu_timer_active = false;
    if (!rapira_cpu_clock) {
        return;
    }
#if defined(ZEND_MAX_EXECUTION_TIMERS) && defined(__linux__)
    struct sigevent sev = {0};
    sev.sigev_notify = SIGEV_THREAD_ID;
    sev.sigev_signo = RAPIRA_TIMER_SIGNAL;
    // zend_timeout_handler accepts only a signal with this value.
    // https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_execute_API.c#L1535
    sev.sigev_value.sival_ptr = (void *)&EG(max_execution_timer_timer);
    sev.sigev_notify_thread_id = (pid_t)syscall(SYS_gettid);
    timer_t cpu;
    if (timer_create(CLOCK_THREAD_CPUTIME_ID, &sev, &cpu) == 0) {
        timer_delete(EG(max_execution_timer_timer));
        EG(max_execution_timer_timer) = cpu;
        rapira_cpu_timer_active = true;
        // Arms the full budget of php_request_startup on the new timer, and
        // clears a timeout that the wall clock recorded before RINIT.
        // https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_execute_API.c#L1724-L1730
        zend_set_timeout(EG(timeout_seconds), false);
    }
#endif
}

// Resets the per-request state as php_request_startup() does, because the
// worker path skips that function.
static void rapira_request_init(void) {
    PG(connection_status) = PHP_CONNECTION_NORMAL;
    PG(header_is_being_sent) = 0;
    // a fatal error can leave these flags set, which breaks later URL opens and
    // error logging
    PG(in_error_log) = false;
    PG(in_user_include) = false;

    // Reuse the timer signal handler that php_request_startup installed for
    // this cycle.
    rapira_receive_timed();

    if (PG(expose_php)) {
        // php_version() is the PHP_VERSION of the loaded libphp, which can be
        // another patch release than the build headers (main/php_main.h)
        char line[128];
        int len =
            slprintf(line, sizeof(line), "X-Powered-By: PHP/%s", php_version());
        sapi_add_header(line, len, 1);
    }

    // from PHP 8.6, output_handler is a zend_string*, and an empty value is
    // NULL (php-src e0221be8)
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

    // skip $_ENV, because its create callback destroys the array before it
    // checks variables_order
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
        php_session_flush(true); // write and close the active session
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
    // skips RINIT
    PS(mod_user_is_open) = false;
    PS(in_save_handler) = false;
    PS(set_handler) = false;
    // a cookie-sourced id clears it (session.c:1564) and only RINIT restores it
    PS(define_sid) = true;
}
#else
static void rapira_reset_session(void) {}
#endif

static void rapira_reset_super_global(void) {
    zval *files = &PG(http_globals)[TRACK_VARS_FILES];
    zval_ptr_dtor(files);
    ZVAL_UNDEF(files);
    // $_SESSION may be IS_INDIRECT; only _del_ind follows the indirection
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
    // the Throwable path uses E_DONT_BAIL and releases the object. Clear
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
    // fci does not outlive this frame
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

    // the guard catches a bailout from the user exception handler
    RAPIRA_GUARD(
        if (rapira_report_uncaught(true)) { outcome = RAPIRA_THROW; }, outcome,
        observed_base);

    // a destructor sweep per unit would run __destruct on live objects
    php_call_shutdown_functions();
    rapira_timer_leave_rust_nobail();
    rapira_observer_end_to(observed_base);
    // the internal frame of handle_request is live, so zend_call_function
    // leaves a throw of a shutdown function pending (Zend/zend_execute_API.c)
    RAPIRA_GUARD(
        if (rapira_report_uncaught(true)) { outcome = RAPIRA_THROW; }, outcome,
        observed_base);
    // the table release frees closure captures, which can run __destruct
    php_free_shutdown_functions();
    rapira_timer_leave_rust_nobail();
    rapira_observer_end_to(observed_base);

    // this must follow every step that runs app code, or the exception is
    // thrown again later. The release can run a __destruct that bails out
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

// sapi_activate resets the slot with no release (SAPI.c), so it leaks per unit
static void rapira_release_header_callback(void) {
#if PHP_VERSION_ID >= 80600
    if (ZEND_FCC_INITIALIZED(SG(send_header_fcc))) {
        zend_fcc_dtor(
            &SG(send_header_fcc)); // self-resets to empty_fcall_info_cache
    }
#else
    if (!Z_ISUNDEF(SG(callback_func))) {
        zval_ptr_dtor(&SG(callback_func));
        ZVAL_UNDEF(&SG(callback_func));
    }
#endif
}

#if PHP_VERSION_ID >= 80700
ZEND_TLS zend_resource *rapira_default_body = NULL;
#endif

// sapi_deactivate and the next form reader clear the pointer. Neither drops
// the SAPI reference. PHP can keep another reference with get_resources().
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/SAPI.c#L472-L477
static void rapira_release_body(void) {
    if (SG(request_info).request_body) {
        zend_resource *body = SG(request_info).request_body->res;
        SG(request_info).request_body = NULL;
#if PHP_VERSION_ID >= 80700
        rapira_default_body = NULL;
#endif
        zend_list_delete(body);
    }
}

// the per-request SAPI teardown (main/main.c:1985,2002,2031)
int rapira_request_teardown(void) {
    int outcome = RAPIRA_OK;
    // the VM pops the stack when handle_request returns, so close frames here
    zend_execute_data *observed_base = EG(current_observed_frame);

    // the output is complete, so publish the response before the module and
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
    // the session write comes before the response, because a store without a
    // lock serves the old session to a request that starts when the response
    // arrives
    RAPIRA_GUARD(rapira_reset_session(), outcome, observed_base);
    rapira_finish_response_nobail(failed || outcome == RAPIRA_BAILOUT ||
                                  CG(unclean_shutdown));
    // the internal frame of handle_request is live, so a throw of the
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

    // The next unit re-arms the timer in rapira_request_init(), and next_unit()
    // disarms it before parking or stopping.

    // the teardown can run __destruct, and a pending throw would reach the next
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
    // the captured trace keeps request objects alive, and only
    // shutdown_executor frees it. The dtor is valid only inside a live request.
    // After php_request_shutdown, rapira_request_shutdown clears the stale zval
    // without a dtor
    zend_try {
        zval_ptr_dtor(&EG(last_fatal_error_backtrace));
        ZVAL_UNDEF(&EG(last_fatal_error_backtrace));
    }
    zend_catch { ZVAL_UNDEF(&EG(last_fatal_error_backtrace)); }
    zend_end_try();
#endif
}

bool rapira_has_execution_timers(void) {
#ifdef ZEND_MAX_EXECUTION_TIMERS
    return true;
#else
    return false;
#endif
}

bool rapira_are_timeouts_disabled(void) { return rapira_timeouts_disabled; }

// Writes a permanent global INI override during MINIT. Updates
// configuration_hash for extensions initialized later (such as OPcache in
// zend_startup_extensions) and any entry already in EG(ini_directives) (which
// ZTS workers copy in zend_copy_ini_directives).
// https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_ini.c#L144-L171
void rapira_set_startup_ini_entry(const char *name, size_t name_len,
                                  const char *value, size_t value_len) {
    zend_string *val = zend_string_init_interned(value, value_len, true);
    HashTable *cfg = php_ini_get_configuration_hash();
    if (cfg != NULL) {
        zval v;
        ZVAL_INTERNED_STR(&v, val);
        zend_hash_str_update(cfg, name, name_len, &v);
    }
    zend_ini_entry *entry =
        zend_hash_str_find_ptr(EG(ini_directives), name, name_len);
    if (entry != NULL) {
        if (entry->on_modify) {
            entry->on_modify(entry, val, entry->mh_arg1, entry->mh_arg2,
                             entry->mh_arg3, ZEND_INI_STAGE_STARTUP);
        }
        if (entry->value != NULL) {
            zend_string_release_ex(entry->value, true);
        }
        entry->value = val;
        entry->orig_value = NULL;
        entry->modified = false;
    }
}

// MINIT still owns the ini table that each worker copies.
// https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_ini.c#L144-L171
void rapira_lock_timeouts(void) {
    if (rapira_timeouts_disabled) {
        rapira_set_startup_ini_entry(ZEND_STRL("max_execution_time"),
                                     ZEND_STRL("0"));
        rapira_set_startup_ini_entry(ZEND_STRL("max_input_time"),
                                     ZEND_STRL("-1"));
        // set_time_limit() uses PHP_INI_USER to change max_execution_time.
        // https://github.com/php/php-src/blob/php-8.6.0/main/main.c#L1603-L1616
        // ini_set() also uses PHP_INI_USER.
        // https://github.com/php/php-src/blob/php-8.6.0/ext/standard/basic_functions.c#L2008-L2054
        zend_ini_entry *execution = zend_hash_str_find_ptr(
            EG(ini_directives), ZEND_STRL("max_execution_time"));
        zend_ini_entry *input = zend_hash_str_find_ptr(
            EG(ini_directives), ZEND_STRL("max_input_time"));
        if (execution) {
            execution->modifiable = PHP_INI_SYSTEM;
        }
        if (input) {
            input->modifiable = PHP_INI_SYSTEM;
        }
    }
}

// Start TSRM before Zend signal handling and SAPI startup.
// https://github.com/php/php-src/blob/php-8.6.0/sapi/embed/php_embed.c#L167-L186
bool rapira_process_init(int expected_threads, bool disable_timeouts) {
    rapira_timeouts_disabled = disable_timeouts;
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
    // after a memory_limit error, php-src calls no function until the request
    // shutdown. zend_call_function() fails, and a debug build can assert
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
    // the call allocates, and a memory_limit bailout with no jump target is
    // exit(-1) (zend.c:1265). From php-8.4.27 and php-8.5.12, every call fails
    // after a memory_limit fatal error (zend_execute_API.c:838), and
    // zend_call_known_function then raises E_CORE_ERROR.
    zend_try {
        // with file_cache_only the array has no restart keys
        // (zend_accelerator_module.c:705)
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

enum {
    RAPIRA_BODY_RAW = 0,
    RAPIRA_BODY_INPUT = 1,
    RAPIRA_BODY_FORM = 2,
};

// Zero-copy read-only body stream backed by Rust Bytes chunks (callbacks.rs).
extern void rapira_rs_buffer_form(void);
extern void *rapira_rs_body_open(uint8_t view, bool *no_buffer);
extern size_t rapira_rs_body_read(void *cursor, char *buf, size_t count);
extern int rapira_rs_body_seek(void *cursor, int64_t offset, int whence,
                               int64_t *newoffs);
extern size_t rapira_rs_body_len(const void *cursor);
extern void rapira_rs_body_drop(void *cursor);
// The Authorization field of the bound request (callbacks.rs); NULL when none.
extern const char *rapira_rs_authorization(void);

static ssize_t rapira_body_stream_write(php_stream *stream, const char *buf,
                                        size_t count) {
    (void)stream;
    (void)buf;
    (void)count;
    return -1;
}

static ssize_t rapira_body_stream_read(php_stream *stream, char *buf,
                                       size_t count) {
    size_t n = rapira_rs_body_read(stream->abstract, buf, count);
    if (n == 0 && count != 0) {
        stream->eof = 1;
    }
    return (ssize_t)n;
}

static int rapira_body_stream_close(php_stream *stream, int close_handle) {
    (void)close_handle;
    if (stream->abstract != NULL) {
        rapira_rs_body_drop(stream->abstract);
        stream->abstract = NULL;
    }
    return 0;
}

static int rapira_body_stream_flush(php_stream *stream) {
    (void)stream;
    return 0;
}

static int rapira_body_stream_seek(php_stream *stream, zend_off_t offset,
                                   int whence, zend_off_t *newoffs) {
    int64_t pos = -1;
    if (rapira_rs_body_seek(stream->abstract, (int64_t)offset, whence, &pos) !=
        0) {
        *newoffs = -1;
        return -1;
    }
    *newoffs = (zend_off_t)pos;
    stream->eof = 0;
    stream->fatal_error = 0;
    return 0;
}

static int rapira_body_stream_stat(php_stream *stream,
                                   php_stream_statbuf *ssb) {
    size_t len = rapira_rs_body_len(stream->abstract);
    if (len == 0) {
        return -1;
    }
    *ssb = (php_stream_statbuf){
        .sb.st_mode = 0444U | S_IFREG,
        .sb.st_size = (zend_off_t)len,
        .sb.st_nlink = 1,
        .sb.st_rdev = -1,
        .sb.st_dev = 0xC,
        .sb.st_blksize = -1,
        .sb.st_blocks = -1,
    };
    return 0;
}

static const php_stream_ops rapira_body_stream_ops = {
    rapira_body_stream_write,
    rapira_body_stream_read,
    rapira_body_stream_close,
    rapira_body_stream_flush,
    "MEMORY",
    rapira_body_stream_seek,
    NULL, /* cast */
    rapira_body_stream_stat,
    NULL, /* set_option */
};

static const php_stream_ops rapira_input_stream_ops = {
    rapira_body_stream_write,
    rapira_body_stream_read,
    rapira_body_stream_close,
    rapira_body_stream_flush,
    "Input",
    rapira_body_stream_seek,
    NULL, /* cast */
    rapira_body_stream_stat,
    NULL, /* set_option */
};

// Match the prefix lookup in sapi_read_post_data().
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/SAPI.c#L160-L179
static bool rapira_has_post_entry(const char *ct) {
    return zend_hash_str_find_ptr_lc(&SG(known_post_content_types), ct,
                                     strcspn(ct, ";, ")) != NULL;
}

// Register the PHP resource before Rust transfers the cursor to it.
static php_stream *rapira_open_body(const php_stream_ops *ops, uint8_t view) {
    php_stream *stream = php_stream_alloc(ops, NULL, 0, "rb");
    bool no_buffer = false;
    stream->abstract = rapira_rs_body_open(view, &no_buffer);
    if (!stream->abstract) {
        php_stream_close(stream);
        return NULL;
    }
    // Only an input with unread transport bytes needs PHP read-ahead.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/streams/streams.c#L678-L705
    if (no_buffer) {
        stream->flags |= PHP_STREAM_FLAG_NO_BUFFER;
    }
    return stream;
}

// SoapServer::handle() rewinds the SAPI stream before it opens php://input.
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/soap/soap.c#L1454-L1455
static void rapira_install_body(uint8_t view) {
    php_stream *stream = rapira_open_body(&rapira_body_stream_ops, view);
    if (stream) {
        stream->flags |= PHP_STREAM_FLAG_NO_FCLOSE;
        SG(request_info).request_body = stream;
#if PHP_VERSION_ID >= 80700
        rapira_default_body = stream->res;
#endif
    }
}

static const php_stream_wrapper *rapira_orig_php_wrapper = NULL;

static php_stream *rapira_open_dup_stdio(int target_fd, const char *mode,
                                         int options STREAMS_DC) {
    if (target_fd == STDIN_FILENO && (options & STREAM_OPEN_FOR_INCLUDE) &&
        !PG(allow_url_include)) {
        if (options & REPORT_ERRORS) {
            php_error_docref(
                NULL, E_WARNING,
                "URL file-access is disabled in the server configuration");
        }
        return NULL;
    }
    int fd = fcntl(target_fd, F_DUPFD_CLOEXEC, 0);
    if (fd == -1) {
        return NULL;
    }
#ifdef S_IFSOCK
    zend_stat_t st = {0};
    if (zend_fstat(fd, &st) == 0 && (st.st_mode & S_IFMT) == S_IFSOCK) {
        php_stream *stream = php_stream_sock_open_from_socket_rel(fd, NULL);
        if (stream != NULL) {
            stream->ops = &php_stream_socket_ops;
            return stream;
        }
        close(fd);
        return NULL;
    }
#endif
    php_stream *stream =
        _php_stream_fopen_from_fd(fd, mode, NULL, false STREAMS_REL_CC);
    if (stream == NULL) {
        close(fd);
    }
    return stream;
}

// Serves php://input directly over the Rust request chunks. Nonempty fixed
// bodies report their size through stat() so file_get_contents('php://input')
// allocates the full buffer once. In CLI mode php://stdin, php://stdout, and
// php://stderr wrap F_DUPFD_CLOEXEC duplicates without NO_CLOSE so ZTS threads
// never race or close FD 0/1/2 process-wide.
static php_stream *
rapira_php_stream_opener(php_stream_wrapper *wrapper, const char *path,
                         const char *mode, int options,
                         zend_string **opened_path,
                         php_stream_context *context STREAMS_DC) {
    const char *sub = path;
    if (!strncasecmp(sub, "php://", 6)) {
        sub += 6;
    }
    if (rapira_cli_mode) {
        if (!strcasecmp(sub, "stdin")) {
            return rapira_open_dup_stdio(STDIN_FILENO, mode,
                                         options STREAMS_REL_CC);
        }
        if (!strcasecmp(sub, "stdout")) {
            return rapira_open_dup_stdio(STDOUT_FILENO, mode,
                                         options STREAMS_REL_CC);
        }
        if (!strcasecmp(sub, "stderr")) {
            return rapira_open_dup_stdio(STDERR_FILENO, mode,
                                         options STREAMS_REL_CC);
        }
    }
    // Native Input borrows a TEMP stream. A Worker can keep Input after
    // the request ends, including an empty input from the boot script.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/standard/php_fopen_wrapper.c#L245-L263
    if (!strcasecmp(sub, "input") &&
        (SG(server_context) || rapira_current_mode() == RAPIRA_MODE_WORKER)) {
        if ((options & STREAM_OPEN_FOR_INCLUDE) && !PG(allow_url_include)) {
            if (options & REPORT_ERRORS) {
                php_error_docref(
                    NULL, E_WARNING,
                    "URL file-access is disabled in the server configuration");
            }
            return NULL;
        }
        if (SG(server_context) && !SG(request_info).request_body) {
            uint8_t view =
                (!SG(request_info).content_type ||
                 (strcmp(SG(request_info).request_method, "POST") != 0 &&
                  !rapira_has_post_entry(SG(request_info).content_type)))
                    ? RAPIRA_BODY_RAW
                    : RAPIRA_BODY_INPUT;
            rapira_install_body(view);
        }
        return rapira_open_body(&rapira_input_stream_ops, RAPIRA_BODY_INPUT);
    }
    return rapira_orig_php_wrapper->wops->stream_opener(
        wrapper, path, mode, options, opened_path, context STREAMS_REL_CC);
}

static const php_stream_wrapper_ops rapira_php_wops = {
    rapira_php_stream_opener,
    NULL, /* close */
    NULL, /* fstat */
    NULL, /* stat */
    NULL, /* opendir */
    "PHP",
    NULL, /* unlink */
    NULL, /* rename */
    NULL, /* mkdir */
    NULL, /* rmdir */
    NULL,
};

static const php_stream_wrapper rapira_php_wrapper = {
    &rapira_php_wops,
    NULL,
    0, /* is_url */
};

// The post reader of the urlencoded entry: the post_max_size check of
// sapi_read_standard_form_data (main/SAPI.c), then the body.
static void rapira_post_reader(void) {
    zend_long post_max_size =
        REQUEST_PARSE_BODY_OPTION_GET(post_max_size, SG(post_max_size));
    if (post_max_size > 0 && SG(request_info).content_length > post_max_size) {
        php_error_docref(NULL, E_WARNING,
                         "POST Content-Length of " ZEND_LONG_FMT
                         " bytes exceeds the limit of " ZEND_LONG_FMT " bytes",
                         SG(request_info).content_length, post_max_size);
        if (!SG(request_info).request_body) {
            return;
        }
    } else {
        rapira_rs_buffer_form();
    }
    rapira_release_body();
    rapira_install_body(RAPIRA_BODY_FORM);
}

#if PHP_VERSION_ID < 80700
// Like php_default_post_reader (main/php_content_types.c), reads the body only
// for a POST with no entry.
static void rapira_default_post_reader(void) {
    if (strcmp(SG(request_info).request_method, "POST") == 0 &&
        !SG(request_info).post_entry) {
        rapira_post_reader();
    }
}
#else
// Saved Content-Type for a POST with no entry in SG(known_post_content_types).
// rapira_pre_request_init hides it from sapi_activate() so PHP skips
// sapi_read_standard_form_data(), and rapira_activate() restores it.
ZEND_TLS const char *rapira_deferred_content_type = NULL;

static int rapira_pre_request_init(void) {
    rapira_deferred_content_type = NULL;
    rapira_default_body = NULL;
    if (SG(server_context) && PG(enable_post_data_reading) &&
        SG(request_info).content_type && SG(request_info).request_method &&
        strcmp(SG(request_info).request_method, "POST") == 0 &&
        !rapira_has_post_entry(SG(request_info).content_type)) {
        rapira_deferred_content_type = SG(request_info).content_type;
        SG(request_info).content_type = NULL;
    }
    return SUCCESS;
}

// For an unsupported POST, request_parse_body() calls the standard reader
// directly. It replaces request_body with a new TEMP before read_post.
// https://github.com/php/php-src/blob/d393421d02a05d15ad80ba0e0482317648328db2/main/SAPI.c#L225-L265
extern size_t rapira_rs_read_post(char *buf, size_t count);

static size_t rapira_read_post(char *buf, size_t count) {
    if (SG(request_info).post_entry || !SG(request_info).request_body) {
        return rapira_rs_read_post(buf, count);
    }

    php_stream *temp = SG(request_info).request_body;
    temp->flags |= PHP_STREAM_FLAG_NO_FCLOSE;
    zend_resource *previous = rapira_default_body;
    rapira_default_body = temp->res;
    if (previous) {
        zend_list_delete(previous);
    }
    // Leave TEMP for the standard reader to rewind. Input streams use the
    // new buffer in Rust and need no copy of the bytes in TEMP.
    rapira_rs_buffer_form();
    return 0;
}
#endif

static int rapira_activate(void) {
#if PHP_VERSION_ID >= 80700
    if (rapira_deferred_content_type != NULL) {
        SG(request_info).content_type = rapira_deferred_content_type;
        rapira_deferred_content_type = NULL;
        rapira_post_reader();
    }
#endif
    // The host received the whole body. Skip the drain in sapi_deactivate.
    // The multipart handler calls read_post directly.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/rfc1867.c#L233-L249
    SG(post_read) = true;
    // php_handle_auth_data allocates. A memory_limit bailout must land in the
    // zend_try around sapi_activate and must not cross a Rust frame
    php_handle_auth_data(rapira_rs_authorization());
    return SUCCESS;
}

void rapira_install_request_hooks(void) {
    if (!rapira_cli_mode) {
        worker_modules[0] =
            zend_hash_str_find_ptr(&module_registry, ZEND_STRL("filter"));
        worker_modules[1] =
            zend_hash_str_find_ptr(&module_registry, ZEND_STRL("imap"));
#if PHP_VERSION_ID < 80700
        // https://github.com/php/php-src/blob/php-8.6.0/main/php_content_types.c#L39-L46
        sapi_register_default_post_reader(rapira_default_post_reader);
#else
        sapi_module.pre_request_init = rapira_pre_request_init;
        sapi_module.read_post = rapira_read_post;
#endif
        sapi_module.activate = rapira_activate;
    }
    php_stream_wrapper *orig = zend_hash_str_find_ptr(
        php_stream_get_url_stream_wrappers_hash_global(), "php", 3);
    if (orig != NULL && orig->wops != NULL &&
        orig->wops->stream_opener != NULL) {
        rapira_orig_php_wrapper = orig;
        php_unregister_url_stream_wrapper("php");
        php_register_url_stream_wrapper("php", &rapira_php_wrapper);
    }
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
    rapira_cpu_clock = cpu_clock;
    // Each thread has its own content type table. Keep the POST handler that
    // mbstring selected.
    // https://github.com/php/php-src/blob/php-8.6.0/main/SAPI.c#L50-L55
    sapi_post_entry *entry = zend_hash_str_find_ptr(
        &SG(known_post_content_types), DEFAULT_POST_CONTENT_TYPE,
        sizeof(DEFAULT_POST_CONTENT_TYPE) - 1);
    if (entry) {
        entry->post_reader = rapira_post_reader;
    }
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
            // only register_user_shutdown_function() uses a name as the key
            // (ext/session). The PHP function register_shutdown_function()
            // appends with a numeric key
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

// the retry is safe, because end_all sets EG(current_observed_frame) to NULL
// (zend_observer.c:322)
int rapira_request_shutdown(void) {
    volatile int bailed = RAPIRA_OK;
    // arm the budget again, because a stale 0 disables max_execution_time in
    // the next cycle, and the boot shutdown functions run under the timer until
    // php_request_shutdown disarms it (main/main.c:1993)
    if (rapira_unit_timeout >= 0) {
        zend_set_timeout(rapira_unit_timeout, false);
    }
    rapira_unit_timeout = -1; // the next cycle captures its budget again
    rapira_timer_armed = false;
    rapira_timer_armed_ms = 0;
    rapira_timer_clear_deferred();
    rapira_timer_rshutdown = false;
    rapira_finishing = false;
#ifdef HAVE_PHP_SESSION
    // left set, it makes RSHUTDOWN skip the handler's close() (mod_user.c:29)
    PS(in_save_handler) = false;
#endif
    // the restore is inside the try, because its hash inserts allocate, and a
    // bailout with no jump target set is exit(-1) (zend.c:1258)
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
    // Shutdown hooks or destructors cannot leave timer state for the next
    // cycle.
    rapira_unit_timeout = -1;
    rapira_timer_armed = false;
    rapira_timer_armed_ms = 0;
    rapira_cpu_timer_active = false;
    rapira_timer_clear_deferred();
    rapira_timer_rshutdown = false;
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
    // fast shutdown skips the backtrace release (zend_execute_API.c:282,309)
    // and the arena free reclaimed it; drop the stale zval without a dtor
    ZVAL_UNDEF(&EG(last_fatal_error_backtrace));
#endif
    // sapi_deactivate_module frees content_type_dup and keeps the pointer, and
    // sapi_activate clears it only for a request with a server context
    // (main/SAPI.c). The next request can be one with no client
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
    Z_CONSTANT_FLAGS(c.value) = 0;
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

static void rapira_set_thread_ini_entry(const char *name, size_t name_len,
                                        const char *value, size_t value_len,
                                        bool lock_system) {
    zend_ini_entry *entry =
        zend_hash_str_find_ptr(EG(ini_directives), name, name_len);
    if (entry == NULL) {
        return;
    }
    zend_string *val = zend_string_init(value, value_len, true);
    if (entry->on_modify &&
        entry->on_modify(entry, val, entry->mh_arg1, entry->mh_arg2,
                         entry->mh_arg3, ZEND_INI_STAGE_STARTUP) != SUCCESS) {
        zend_string_release_ex(val, true);
        return;
    }
    if (entry->orig_value != NULL) {
        zend_string_release_ex(entry->orig_value, true);
    }
    if (entry->value != NULL) {
        zend_string_release_ex(entry->value, true);
    }
    entry->value = val;
    entry->orig_value = NULL;
    entry->modified = false;
    if (lock_system) {
        entry->modifiable = PHP_INI_SYSTEM;
    }
}

// Sets max_execution_time=0 and max_input_time=-1 on this secondary ZTS
// thread's private EG(ini_directives) table before php_request_startup() runs
// so Zend never arms a POSIX timer or process-wide setitimer on this thread.
void rapira_disable_execution_timeout(void) {
    bool lock_system = !rapira_has_execution_timers();
    rapira_set_thread_ini_entry(ZEND_STRL("max_execution_time"), ZEND_STRL("0"),
                                lock_system);
    rapira_set_thread_ini_entry(ZEND_STRL("max_input_time"), ZEND_STRL("-1"),
                                lock_system);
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
