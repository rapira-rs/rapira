pub mod bindings;

pub mod callbacks;
mod cli;
mod context;
mod diagnostics;
mod engine;
mod env;
pub mod exchange;
pub mod exit;
pub mod future;
mod log;
mod module;
mod otel;
pub mod plugin;
pub mod pool;
pub mod queue;
mod reload;
mod runtime;
mod spawn;
mod start;
pub mod stream;
pub mod types;
#[cfg(not(php84))]
mod vfs;
mod watchdog;
pub mod work;
mod worker;
pub mod zend;

use std::ffi::c_int;

pub use bindings::*;
pub use cli::CliIniConfig;
pub use context::HttpIdentity;
pub use engine::{Engine, PhpIni, PluginHooks, linked_php_version};
pub(crate) use runtime::is_cli_mode;
pub use runtime::{RuntimeContext, runtime_context};
pub use spawn::{CycleAction, PhpThreadConfig, spawn_php_thread};
pub use types::{Addr, CgiExchange, CgiResponder, Request};
pub use watchdog::block_timer_signal;

// bindgen names the Zend SUCCESS and FAILURE constants differently across php-src versions, so the values are hardcoded.
pub const SUCCESS: c_int = 0;
pub const FAILURE: c_int = -1;

// The request shims return RAPIRA_OK, RAPIRA_BAILOUT or RAPIRA_THROW (rapira_sapi.h).
unsafe extern "C" {
    pub(crate) fn rapira_clear_last_error();
    pub(crate) fn rapira_request_teardown() -> c_int;
    // Holds the shutdown functions of the boot until the cycle ends (module.c).
    pub(crate) fn rapira_stash_boot_shutdown_functions();
    // Commits boot INI changes as the per-unit baseline until cycle end (module.c).
    pub(crate) fn rapira_stash_boot_ini() -> bool;
    // Restores per-unit INI changes back to the boot baseline (module.c).
    pub(crate) fn rapira_restore_unit_ini() -> c_int;
    pub(crate) fn rapira_request_activate() -> c_int;
    pub(crate) fn rapira_install_request_hooks();
    pub(crate) fn rapira_request_shutdown() -> c_int;
    // rapira_receive_untimed disarms the execution timer while the app waits in receive(). rapira_receive_timed arms it again with the captured per-cycle budget when the host hands out a unit, and rapira_extend_timeout refreshes the live budget on multi-unit progress (module.c).
    pub(crate) fn rapira_receive_untimed();
    pub(crate) fn rapira_receive_timed();
    pub(crate) fn rapira_extend_timeout();
    // Creates the object of a unit in rv and returns the address of its held word, a rapira_held (rapira_dispatcher.c).
    pub(crate) fn rapira_unit_object(
        rv: *mut zval,
        ce: *mut zend_class_entry,
    ) -> *mut std::ffi::c_void;
    // C shims (module.c) over rapira_rs_ub_write and rapira_rs_flush. Both run header/abort bailouts from C so a longjmp never crosses a Rust catch_unwind frame.
    pub(crate) fn rapira_ub_write(str_: *const std::os::raw::c_char, len: usize) -> usize;
    pub(crate) fn rapira_flush(server_context: *mut std::ffi::c_void);

    pub(crate) fn rapira_run_handler(
        fci: *mut zend_fcall_info,
        fcc: *mut zend_fcall_info_cache,
    ) -> c_int;
    // Returns -1 with no OPcache. Otherwise it returns a set of flags: 1 when OPcache serves this app instance, 2 when a restart is pending, 4 when a restart runs now. Writes last_restart_time (module.c).
    pub(crate) fn rapira_opcache_state(last_restart: *mut zend_long) -> c_int;
    // Calls opcache_reset() (module.c).
    pub(crate) fn rapira_opcache_reset();
    // Returns a permanent interned string, which PHP never refcounts or frees (wrapper.c).
    pub(crate) fn rapira_permanent_string(
        s: *const std::os::raw::c_char,
        len: usize,
    ) -> *mut zend_string;

    pub(crate) fn rapira_set_cli_mode(enabled: bool);
    pub(crate) fn rapira_are_timeouts_disabled() -> bool;
    pub(crate) fn rapira_disable_execution_timeout();
    pub(crate) fn rapira_clear_had_fatal();
    pub(crate) fn rapira_take_had_fatal() -> bool;
    pub(crate) fn rapira_cli_execute_script(script_path: *const std::os::raw::c_char) -> bool;

    pub(crate) static mut rapira_module_entry: zend_module_entry;
    // OPcache calls it in the process that schedules a restart (Zend/zend.h).
    pub(crate) static mut zend_accel_schedule_restart_hook:
        Option<unsafe extern "C" fn(reason: c_int)>;
}
