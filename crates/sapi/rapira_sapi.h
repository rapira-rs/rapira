#ifndef RAPIRA_SAPI_H
#define RAPIRA_SAPI_H

// clang-format off
#include <Zend/zend_exceptions.h>
#include <Zend/zend_enum.h>
#include <Zend/zend_fibers.h>
#include <Zend/zend_interfaces.h>
#include <main/php.h>
#include <ext/standard/basic_functions.h>
#include <main/php_main.h>
#include <main/php_variables.h>
// clang-format on

#ifndef ZTS
#error "Rapira requires ZTS PHP (--enable-zts)"
#endif

#ifdef HAVE_PHP_SESSION
#include <ext/session/php_session.h>
#endif
#include <Zend/zend_observer.h>
#include <ext/json/php_json.h>
#include <ext/spl/spl_exceptions.h>
#include <ext/standard/head.h>
#include <main/php_ini.h>

// rapira_php_build::compile defines it
#ifndef RAPIRA_VERSION
#define RAPIRA_VERSION "0.0.0-dev"
#endif

// array_init_size and zend_array_is_list need C wrappers for
// Rust.
void rapira_array_init(zval *zv, uint32_t size);
bool rapira_array_is_list(HashTable *ht);
// ZVAL_OBJ_COPY is a macro; the shim looks up the case called name in the enum
// class ce and writes it into dst with a new reference
void rapira_zval_enum_case(zval *dst, zend_class_entry *ce, const char *name);
// ZVAL_STRINGL is a macro; the shim writes a new non-interned string into zv
void rapira_zval_stringl(zval *zv, const char *s, size_t len);
// ZVAL_NEW_STR and ZVAL_EMPTY_STRING are macros; the shim writes a new string
// of len bytes into zv and returns its buffer for the caller to fill. For len 0
// it writes the empty string and returns NULL.
char *rapira_zval_string_alloc(zval *zv, size_t len);
// ZVAL_STRINGL_FAST is a macro; the shim registers the variable called name
// with the string value val through php_register_known_variable. The name must
// be non-empty and non-numeric, have no NUL, ' ', '.' or '[', and not be "this"
// or "GLOBALS".
void rapira_register_known_stringl(const char *name, size_t name_len,
                                   const char *val, size_t val_len,
                                   zval *track_vars_array);
// ZVAL_STRINGL_FAST is a macro; the shim stores the string value val in the
// hash table ht under key through zend_hash_update.
void rapira_hash_update_stringl(HashTable *ht, zend_string *key,
                                const char *val, size_t val_len);
// Returns a permanent interned string, which PHP never refcounts or frees.
zend_string *rapira_permanent_string(const char *s, size_t len);

// The PHP globals struct of the calling thread. Rust reads each ZTS global
// through these accessors because SG, EG, PG and CG are thread-local macros.
sapi_globals_struct *rapira_sg(void);
zend_executor_globals *rapira_eg(void);
php_core_globals *rapira_pg(void);
zend_compiler_globals *rapira_cg(void);

// The signal and the interval timer of zend_set_timeout.
// https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_execute_API.c#L1656-L1697
#ifdef ZEND_MAX_EXECUTION_TIMERS
#define RAPIRA_TIMER_SIGNAL SIGRTMIN
#elifdef HAVE_SETITIMER
#if defined(__CYGWIN__) || defined(__PASE__) ||                                \
    (defined(__aarch64__) && defined(__APPLE__))
#define RAPIRA_TIMER_SIGNAL SIGALRM
#define RAPIRA_ZEND_ITIMER ITIMER_REAL
#else
#define RAPIRA_TIMER_SIGNAL SIGPROF
#define RAPIRA_ZEND_ITIMER ITIMER_PROF
#endif
#endif

// The saved execution timer of this thread: a POSIX timer with
// ZEND_MAX_EXECUTION_TIMERS, else the setitimer timer of zend_set_timeout.
#ifdef ZEND_MAX_EXECUTION_TIMERS
typedef struct itimerspec rapira_timer;
#else
typedef struct itimerval rapira_timer;
#endif
// Return values of rapira_timer_pause().
enum {
    RAPIRA_TIMER_UNARMED = 0,
    RAPIRA_TIMER_PAUSED = 1,
    RAPIRA_TIMER_EXPIRED = 2,
};
// Stops the timer and writes its old value to saved. Returns
// RAPIRA_TIMER_PAUSED when time remains, RAPIRA_TIMER_EXPIRED when a positive
// timeout already hit zero, or RAPIRA_TIMER_UNARMED when no timeout is active.
// Must run inside a deferred timer scope.
int rapira_timer_pause(rapira_timer *saved);
// Returns the remaining time in saved, in nanoseconds.
uint64_t rapira_timer_remaining_ns(const rapira_timer *saved);
// Enters a Rust FFI scope that defers execution-timer resume until C returns.
// Always pair with rapira_timer_leave_rust(prev) or
// rapira_timer_leave_rust_nobail(prev).
bool rapira_timer_enter_rust(void);
// Leaves the Rust FFI scope. The outermost call resumes any deferred timer
// or invokes zend_timeout() when the timer expired during the Rust call.
void rapira_timer_leave_rust(bool prev);
// Leaves the Rust FFI scope without calling zend_timeout(). Use in RSHUTDOWN,
// zend_catch, and teardown paths that must not bail out uncaught.
void rapira_timer_leave_rust_nobail(bool prev);
// Resets deferred timer state after a bailout or request teardown.
void rapira_timer_clear_deferred(void);
// Marks that PHP_RSHUTDOWN_FUNCTION(rapira) is active after
// php_request_shutdown called zend_unset_timeout(), so rapira_timer_pause()
// treats the disarmed timer as unarmed instead of expired.
void rapira_timer_set_rshutdown(bool active);
// Defers restoring saved until rapira_timer_leave_rust*(). Must run inside a
// deferred timer scope.
void rapira_timer_finish_saved(const rapira_timer *saved);
// Defers restoring remaining_ns until rapira_timer_leave_rust*(), or marks
// timeout when remaining_ns is zero. Must run inside a deferred timer scope.
void rapira_timer_finish_ns(uint64_t remaining_ns);
// Marks EG(timed_out) and EG(vm_interrupt), and records deferred expiry
// when inside a Rust FFI scope.
void rapira_mark_timed_out(void);
// Returns true when EG(timed_out) is set on this PHP thread.
bool rapira_timed_out(void);
// Returns true when this worker pool uses execution_clock = "cpu".
bool rapira_is_cpu_clock(void);
// Moves the execution timer of this thread to the CPU clock of the thread, if
// the pool of the thread uses the cpu clock. RINIT calls it.
void rapira_timer_use_cpu_clock(void);

// The worker maps rapira_config::Mode to these values.
enum {
    RAPIRA_MODE_CLASSIC = 0,
    RAPIRA_MODE_WORKER = 1,
    RAPIRA_MODE_DISPATCHER = 2,
};

// The plugin record. Each plugin defines one; its register function assigns the
// classes in MINIT.
typedef struct {
    zend_class_entry *dispatcher;
    zend_class_entry *info;
} rapira_plugin;

bool rapira_has_execution_timers(void);
void rapira_set_startup_ini_entry(const char *name, size_t name_len,
                                  const char *value, size_t value_len);
void rapira_lock_timeouts(void);
// Each PHP thread calls start before its first request and end after its last
// request. The plugin and the name must live until the thread ends. The name
// has name_len bytes. cpu_clock is true when the pool of the thread sets
// execution_clock to cpu.
void rapira_thread_start(int mode, const rapira_plugin *plugin,
                         const char *name, size_t name_len, bool cpu_clock);
void rapira_thread_end(void);
void rapira_set_dispatcher(int mode, const rapira_plugin *plugin,
                           const char *name, size_t name_len);
int rapira_current_mode(void);
// A plugin register function calls it after it assigns the classes of the
// record. It gives the shared handlers to the Dispatcher and DispatcherInfo
// classes.
void rapira_plugin_wire(const rapira_plugin *plugin);
// Plugin lifecycle hooks installed by the engine before MINIT. Any callback may
// be NULL. rshutdown runs from PHP_RSHUTDOWN to release ZEND_TLS memos; forget
// runs from rapira_request_shutdown after a bailout to clear memos without a
// dtor.
typedef struct {
    void (*register_classes)(void);
    void (*rshutdown)(void);
    void (*forget)(void);
} rapira_plugin_hooks;

// The engine sets these hooks before MINIT registers the plugin classes.
extern const rapira_plugin_hooks *rapira_plugins;
extern size_t rapira_plugin_count;

// Return values of rapira_rs_handle_request (worker.rs);
// rapira_dispatcher.c reads them.
enum {
    RAPIRA_HANDLE_STOP = 0,
    RAPIRA_HANDLE_CONTINUE = 1,
    RAPIRA_HANDLE_RECYCLE = 2,
};

// Return values of the request shims in module.c.
enum { RAPIRA_OK = 0, RAPIRA_BAILOUT = 1, RAPIRA_THROW = 3 };

// RSHUTDOWN releases the memoized plugin Dispatcher (rapira_dispatcher.c)
void rapira_dispatcher_release(void);
// rapira_request_shutdown calls it after each request shutdown. It clears the
// memo without a dtor when a bailout in RSHUTDOWN skipped the release.
void rapira_dispatcher_forget(void);

// CLI execution mode (module.c)
void rapira_set_cli_mode(bool enabled);
// Returns whether startup locked execution timeouts off globally (module.c).
bool rapira_are_timeouts_disabled(void);
// Disarms the execution timer and sets max_execution_time=0 for the active
// request on a secondary PHP thread (module.c).
void rapira_disable_execution_timeout(void);
void rapira_clear_had_fatal(void);
bool rapira_take_had_fatal(void);
bool rapira_cli_execute_script(const char *script_path);

// rust glue
// the seal of the current CGI reply (worker.rs)
extern void rapira_rs_finish_response(bool flush_failed);
// Seals the current CGI reply inside a nobail deferred timer scope (module.c).
void rapira_finish_response_nobail(bool flush_failed);
bool rapira_flush_failed(void);
// Drops the putenv() writes of the PHP request (env.rs).
extern void rapira_rs_env_clear(void);
// The SAPI getenv callback (rapira_env.c). PHP reads it for ${NAME} in INI
// text.
#if PHP_VERSION_ID >= 80700
zend_string *rapira_sapi_getenv(const char *name, size_t name_len);
#else
char *rapira_sapi_getenv(const char *name, size_t name_len);
#endif

// The unit behind a Work object. It is the first field of the C prefix of every
// class that receive() hands out. Rust owns the two words (HeldPtr in work.rs);
// C passes the address and never reads the words. A zeroed rapira_held holds no
// unit. zend_object_alloc zeroes the prefix, so a fresh object holds no unit.
typedef struct {
    void *words[2];
} rapira_held;

// Returns the held word of a unit object. The prefix starts handlers.offset
// bytes before the object (rapira_object_create), and the held word is its
// first field.
static zend_always_inline rapira_held *rapira_held_of(zend_object *obj) {
    return (rapira_held *)((char *)obj - obj->handlers->offset);
}

// free_obj of a unit class passes the held word of the object, and Rust
// reclaims the unit (work.rs)
extern void rapira_rs_held_drop(rapira_held *held);

// Shared C prefix for every dispatcher unit class (HTTP Exchange, gRPC
// UnaryCall, gRPC ServerStreamingCall). zend_object_alloc zeroes the prefix,
// so held is None and memos start as IS_UNDEF.
typedef struct {
    rapira_held held;
    zval memos[2];
    zend_object std;
} rapira_unit_obj;
static_assert(offsetof(rapira_unit_obj, held) == 0,
              "the held word must be the first field of rapira_unit_obj");

static zend_always_inline rapira_unit_obj *rapira_unit_from(zend_object *obj) {
    return (rapira_unit_obj *)((char *)obj - offsetof(rapira_unit_obj, std));
}

// The counts of a DispatcherInfo object are before zend_object std:
// https://www.zend.com/resources/php-extensions/embedding-c-data-into-php-objects
typedef struct {
    zend_long pending;
    zend_long active;
    zend_object std;
} rapira_dispatcher_info_obj;

// Outcome state of a host-created Rapira\Internal\Future object.
enum {
    RAPIRA_FUTURE_PENDING = 0,
    RAPIRA_FUTURE_RESOLVED = 1,
    RAPIRA_FUTURE_REJECTED = 2,
};

// Return codes of rapira_rs_future_await (future.rs).
enum {
    RAPIRA_FUTURE_AWAIT_RESOLVED = 0,
    RAPIRA_FUTURE_AWAIT_REJECTED = 1,
    RAPIRA_FUTURE_AWAIT_TIMEOUT = 2,
    RAPIRA_FUTURE_AWAIT_INTERRUPTED = 3,
};

// Fat-pointer slot mirroring Rust FuturePtr(Option<NonNull<dyn ErasedFuture>>).
// zend_object_alloc zeroes the prefix, so a fresh object holds None.
typedef struct {
    void *words[2];
} rapira_future_handle;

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

// Initializes rv as a pending Rapira\Internal\Future and returns its handle
// slot for Rust to write the Arc fat pointer into.
rapira_future_handle *rapira_future_init_pending(zval *rv);
// Initializes rv as an already-resolved Rapira\Internal\Future and returns its
// memo zval for the caller to populate.
zval *rapira_future_init_resolved(zval *rv);

extern bool rapira_rs_future_is_complete(const rapira_future_handle *handle);
extern int rapira_rs_future_await(rapira_future_handle *handle,
                                  int64_t timeout_us, zval *memo,
                                  zend_class_entry **ex_ce);
extern void rapira_rs_future_drop(rapira_future_handle *handle);

// Class entries of the base stubs; rapira_register_classes assigns them in
// MINIT, before the plugin classes register and before any object of these
// classes can exist. Rust binds the entries it reads as static muts
// (allowed_bindings.rs); the others are C-only.
extern zend_class_entry *rapira_ce_throwable;
extern zend_class_entry *rapira_ce_work;
extern zend_class_entry *rapira_ce_dispatcher;
extern zend_class_entry *rapira_ce_dispatcher_info;
extern zend_class_entry *rapira_ce_future;
extern zend_class_entry *rapira_ce_internal_future;
extern zend_class_entry *rapira_ce_log_level;
extern zend_class_entry *rapira_ce_mode;
extern zend_class_entry *rapira_ce_closed_exception;
extern zend_class_entry *rapira_ce_timeout_exception;
extern zend_class_entry *rapira_ce_work_discarded_exception;
extern zend_class_entry *rapira_ce_no_dispatcher_error;
extern zend_class_entry *rapira_ce_not_in_worker_mode_error;
extern zend_class_entry *rapira_ce_already_finalized_error;
extern zend_class_entry *rapira_ce_no_client_error;
extern zend_class_entry *rapira_ce_tls;
extern zend_class_entry *rapira_ce_inet_address;
extern zend_class_entry *rapira_ce_unix_address;
extern zend_class_entry *rapira_ce_otel_scope;
extern zend_class_entry *rapira_ce_otel_span_kind;
extern zend_class_entry *rapira_ce_otel_status_code;
extern zend_class_entry *rapira_ce_otel_status;
extern zend_class_entry *rapira_ce_otel_event;
extern zend_class_entry *rapira_ce_otel_link;
extern zend_class_entry *rapira_ce_otel_span;

// create_object for every class with a C prefix; the handler offset gives the
// prefix size.
zend_object *rapira_object_create(zend_class_entry *ce);

// called from PHP_MINIT_FUNCTION
void rapira_register_classes(void);
void rapira_register_future_classes(void);
void rapira_register_otel_classes(void);
extern void rapira_rs_otel_export_span(zend_object *span);
// Checks the Rapira\InetAddress|Rapira\UnixAddress union that arginfo cannot
// enforce, because PHP checks the arg types of internal functions only in debug
// builds. Returns false with a TypeError pending.
bool rapira_address_arg(zval *zv, uint32_t num);
// writes the string property name, or null when value is NULL
static zend_always_inline void
rapira_prop_str_or_null(zend_class_entry *ce, zend_object *obj,
                        const char *name, size_t name_len, zend_string *value) {
    if (value) {
        zend_update_property_str(ce, obj, name, name_len, value);
    } else {
        zend_update_property_null(ce, obj, name, name_len);
    }
}
// writes the zval property name, or null when value is NULL
static zend_always_inline void
rapira_prop_obj_or_null(zend_class_entry *ce, zend_object *obj,
                        const char *name, size_t name_len, zval *value) {
    if (value) {
        zend_update_property(ce, obj, name, name_len, value);
    } else {
        zend_update_property_null(ce, obj, name, name_len);
    }
}
// Binds create_object and the shared rapira_unit_obj handlers for a unit class.
void rapira_unit_wire(zend_class_entry *ce);
// Call after php_module_startup and before the first worker starts.
void rapira_install_request_hooks(void);

#if PHP_VERSION_ID >= 80500
// In-memory VFS hooks (rapira_vfs.c). They do nothing unless rapira_bundle
// installed a VFS.
void rapira_vfs_minit(void);
const char *rapira_vfs_get_cwd(size_t *len);
void rapira_vfs_set_cwd_from_script(const char *script_path);
zend_stat_t *rapira_vfs_get_stat(void);
#endif

// The Dispatcher, DispatcherInfo and Work methods that every plugin shares, and
// the private constructors of its host-created classes. The plugin stubs name
// them with @implementation-alias, so the plugin arginfo points at them
// directly.
ZEND_FUNCTION(rapira_sapi_dispatcher_name);
ZEND_FUNCTION(rapira_sapi_receive);
ZEND_FUNCTION(rapira_sapi_try_receive);
ZEND_FUNCTION(rapira_sapi_get_info);
ZEND_FUNCTION(rapira_sapi_pending_count);
ZEND_FUNCTION(rapira_sapi_active_count);
ZEND_FUNCTION(rapira_sapi_is_finalized);
ZEND_FUNCTION(rapira_sapi_is_cancelled);
ZEND_FUNCTION(rapira_sapi_dispatcher_construct);
ZEND_FUNCTION(rapira_sapi_host_created);

// Throws a fallback error and returns from the internal function when ok is
// false. Rust throws before it reports false, and the zend_throw_error here
// covers a missing throw.
#define RAPIRA_THROW_UNLESS_OK(ok, what)                                       \
    do {                                                                       \
        if (!(ok)) {                                                           \
            if (!EG(exception)) {                                              \
                zend_throw_error(NULL, "%s failed", what);                     \
            }                                                                  \
            RETURN_THROWS();                                                   \
        }                                                                      \
    } while (0)

// Returns from the internal function when call reports false. Wraps the Rust
// call in a deferred timer scope so kernel signals never fire across live Rust
// frames.
#define RAPIRA_RETURN_THROWS_UNLESS(call, what)                                \
    do {                                                                       \
        bool rapira_timer_prev_ = rapira_timer_enter_rust();                   \
        bool rapira_ok_ = (call);                                              \
        rapira_timer_leave_rust(rapira_timer_prev_);                           \
        RAPIRA_THROW_UNLESS_OK(rapira_ok_, what);                              \
    } while (0)

// https://www.zend.com/resources/php-extensions/embedding-c-data-into-php-objects
static zend_always_inline rapira_dispatcher_info_obj *
rapira_dispatcher_info_from(zend_object *obj) {
    return (rapira_dispatcher_info_obj *)((char *)obj -
                                          offsetof(rapira_dispatcher_info_obj,
                                                   std));
}

#endif // RAPIRA_SAPI_H
