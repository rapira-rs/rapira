#include "rapira_sapi_internal.h"

#if PHP_VERSION_ID >= 80700
#include <stdatomic.h>
typedef atomic_bool rapira_interrupt_flag;
#define rapira_load_flag atomic_load
#define rapira_store_flag atomic_store
#else
#include <Zend/zend_atomic.h>
typedef zend_atomic_bool rapira_interrupt_flag;
#define rapira_load_flag zend_atomic_bool_load_ex
#define rapira_store_flag zend_atomic_bool_store_ex
#endif
#include <main/php_ini.h>
#include <time.h>
#ifdef __linux__
#include <sys/syscall.h>
#include <unistd.h>
#endif

typedef struct {
    rapira_interrupt_flag *timed_out;
    rapira_interrupt_flag *vm_interrupt;
} rapira_interrupt_flags;

int rapira_timer_signal(void) {
#ifdef RAPIRA_TIMER_SIGNAL
    return RAPIRA_TIMER_SIGNAL;
#else
    return 0;
#endif
}

rapira_interrupt_flags rapira_watchdog_capture(void) {
    return (rapira_interrupt_flags){&EG(timed_out), &EG(vm_interrupt)};
}

void rapira_watchdog_fire(const rapira_interrupt_flags *slot) {
    rapira_store_flag(slot->timed_out, true);
    rapira_store_flag(slot->vm_interrupt, true);
}

void rapira_watchdog_clear(const rapira_interrupt_flags *slot) {
    // The VM also uses vm_interrupt for pending extension callbacks.
    // https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_vm_def.h#L10737-L10753
    rapira_store_flag(slot->timed_out, false);
}

static bool rapira_timeouts_disabled = false;

void rapira_timer_init_process(bool disable_timeouts) {
    rapira_timeouts_disabled = disable_timeouts;
}

bool rapira_has_execution_timers(void) {
#ifdef ZEND_MAX_EXECUTION_TIMERS
    return true;
#else
    return false;
#endif
}

bool rapira_are_timeouts_disabled(void) { return rapira_timeouts_disabled; }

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

// True when the pool of this thread sets execution_clock to cpu.
ZEND_TLS bool rapira_cpu_clock = false;
// True when the current request actually installed a thread CPU-time timer.
ZEND_TLS bool rapira_cpu_timer_active = false;

void rapira_timer_init_thread(bool cpu_clock) { rapira_cpu_clock = cpu_clock; }

void rapira_timer_clear_deferred(void) {
    rapira_timer_defer = false;
    rapira_timer_pending.mode = RAPIRA_RESUME_NONE;
}

void rapira_timer_set_rshutdown(bool active) {
    rapira_timer_rshutdown = active;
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

void rapira_timer_reset_before_shutdown(void) {
    // Arm the budget again, because a stale 0 disables max_execution_time in
    // the next cycle, and the boot shutdown functions run under the timer until
    // php_request_shutdown disarms it (main/main.c:1993).
    if (rapira_unit_timeout >= 0) {
        zend_set_timeout(rapira_unit_timeout, false);
    }
    rapira_unit_timeout = -1;
    rapira_timer_armed = false;
    rapira_timer_armed_ms = 0;
    rapira_timer_clear_deferred();
    rapira_timer_rshutdown = false;
}

void rapira_timer_reset_after_shutdown(void) {
    // Shutdown hooks or destructors cannot leave timer state for the next
    // cycle.
    rapira_unit_timeout = -1;
    rapira_timer_armed = false;
    rapira_timer_armed_ms = 0;
    rapira_cpu_timer_active = false;
    rapira_timer_clear_deferred();
    rapira_timer_rshutdown = false;
}

bool rapira_timed_out(void) { return rapira_load_flag(&EG(timed_out)); }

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
    rapira_store_flag(&EG(timed_out), true);
    rapira_store_flag(&EG(vm_interrupt), true);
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
void rapira_timer_leave_rust_nobail(void) {
    rapira_timer_leave_rust_inner(false, false);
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
        if (entry->on_modify &&
            entry->on_modify(entry, val, entry->mh_arg1, entry->mh_arg2,
                             entry->mh_arg3,
                             ZEND_INI_STAGE_STARTUP) != SUCCESS) {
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
