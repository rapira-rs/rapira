use crate::*;
use std::{
    ffi::CString,
    os::raw::c_char,
    ptr::{null, null_mut},
    sync::OnceLock,
};

static CLI_EXECUTABLE_LOCATION: OnceLock<CString> = OnceLock::new();

unsafe fn set_ini_default(hash: *mut HashTable, name: &std::ffi::CStr, value: &std::ffi::CStr) {
    // SAFETY: called only during SAPI ini_defaults setup while zend_string_init_interned is initialized.
    unsafe {
        let intern = zend_string_init_interned.expect("set by zend_startup");
        let mut v: zval = std::mem::zeroed();
        v.value.str_ = intern(value.as_ptr(), value.count_bytes(), true);
        v.u1.type_info = IS_STRING;
        zend_hash_str_update(hash, name.as_ptr(), name.count_bytes(), &mut v);
    }
}

/// Runs before PHP parses php.ini (main/php_ini.c:420), so an explicit user value overrides these defaults. The interned strings of the startup stage are permanent, so the release in config_zval_dtor does nothing.
unsafe extern "C" fn ini_defaults(configuration_hash: *mut HashTable) {
    for (name, value) in [
        (c"display_errors", c"0"),
        (c"log_errors", c"1"),
        // An app instance holds the OPcache usage lock for its whole life, so after this timeout OPcache kills the workers that hold it (kill_all_lockers in ext/opcache/ZendAccelerator.c).
        (c"opcache.force_restart_timeout", c"0"),
    ] {
        unsafe { set_ini_default(configuration_hash, name, value) };
    }
}

unsafe extern "C" fn cli_ini_defaults(configuration_hash: *mut HashTable) {
    for (name, value) in [
        (c"display_errors", c"1"),
        (c"opcache.enable_cli", c"1"),
        (c"opcache.force_restart_timeout", c"0"),
    ] {
        unsafe { set_ini_default(configuration_hash, name, value) };
    }
}

fn cli_executable_location() -> *mut c_char {
    use std::os::unix::ffi::OsStrExt;
    CLI_EXECUTABLE_LOCATION
        .get_or_init(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| CString::new(p.as_os_str().as_bytes()).ok())
                .unwrap_or_else(|| c"rapira".to_owned())
        })
        .as_ptr()
        .cast_mut()
}

/// Server mode on 8.4 uses "fastcgi", because OPcache <= 8.4 starts only for the allowlist of accel_find_sapi(). PHP 8.5 removes that allowlist (https://github.com/php/php-src/commit/3088d6406847dd425dd43122f5de57cc97aa4408). CLI mode always uses "cli".
pub(crate) fn build_sapi_module(cli: bool) -> sapi_module_struct {
    let name = if cli {
        c"cli"
    } else {
        #[cfg(php84)]
        {
            c"fastcgi"
        }
        #[cfg(not(php84))]
        {
            c"rapira"
        }
    };
    let pretty_name = if cli { c"Rapira CLI" } else { c"Rapira" };
    sapi_module_struct {
        name: name.as_ptr() as *mut c_char,
        pretty_name: pretty_name.as_ptr() as *mut c_char,
        startup: None,
        shutdown: None,
        // rapira_install_request_hooks (module.c) sets activate, and default_post_reader (PHP < 8.7) or pre_request_init and read_post (PHP >= 8.7), after php_module_startup.
        activate: None,
        deactivate: None,
        ub_write: Some(rapira_ub_write),
        flush: Some(if cli {
            callbacks::cli_flush
        } else {
            rapira_flush
        }),
        get_stat: None,
        getenv: if cli { None } else { Some(rapira_sapi_getenv) },
        header_handler: None,
        send_headers: Some(callbacks::send_headers),
        send_header: None,
        read_post: Some(callbacks::rapira_rs_read_post),
        read_cookies: Some(callbacks::read_cookies),
        register_server_variables: Some(callbacks::register_server_variables),
        log_message: Some(callbacks::log_message),
        get_request_time: None,
        #[cfg(not(php87))]
        terminate_process: None,
        php_ini_path_override: null_mut(),
        #[cfg(not(php87))]
        default_post_reader: if cli {
            None
        } else {
            Some(php_default_post_reader)
        },
        treat_data: Some(php_default_treat_data),
        executable_location: if cli {
            cli_executable_location()
        } else {
            null_mut()
        },
        php_ini_ignore: 0,
        php_ini_ignore_cwd: 1,
        #[cfg(not(php87))]
        get_fd: None,
        #[cfg(not(php87))]
        force_http_10: None,
        #[cfg(not(php87))]
        get_target_gid: None,
        #[cfg(not(php87))]
        get_target_uid: None,
        input_filter: Some(php_default_input_filter),
        ini_defaults: Some(if cli { cli_ini_defaults } else { ini_defaults }),
        phpinfo_as_text: c_int::from(cli),
        ini_entries: null_mut(),
        additional_functions: null(),
        input_filter_init: None,
        sapi_error: Some(zend_error),
        #[cfg(not(php84))]
        pre_request_init: None,
    }
}
