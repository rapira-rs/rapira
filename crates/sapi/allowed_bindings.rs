&[
    "sapi_module_struct", "sapi_headers_struct", "sapi_header_struct", "sapi_request_info",
    "zend_file_handle", "zend_module_entry", "zend_string", "zval", "HashTable", "zend_long",
    "zend_fcall_info", "zend_fcall_info_cache",
    "sapi_startup", "php_module_startup", "php_request_startup",
    "php_execute_script", "zend_error", "zend_stream_init_filename", "zend_destroy_file_handle",
    "RAPIRA_MODE_CLASSIC", "RAPIRA_MODE_WORKER",
    "RAPIRA_MODE_DISPATCHER", "RAPIRA_OK", "RAPIRA_BAILOUT", "RAPIRA_THROW",
    "RAPIRA_HANDLE_STOP", "RAPIRA_HANDLE_CONTINUE", "RAPIRA_HANDLE_RECYCLE",
    // the two halves of the linked-libphp version check, and the linked version string
    "PHP_VERSION_ID", "php_version_id", "php_version",
    // MINIT-written class-entry globals the Rust builder reads (static mut)
    "rapira_ce_inet_address",
    "rapira_ce_unix_address", "rapira_ce_already_finalized_error",
    "rapira_ce_no_client_error",
    "rapira_ce_timeout_exception", "rapira_ce_closed_exception",
    "rapira_ce_future", "rapira_ce_internal_future",
    "RAPIRA_FUTURE_PENDING", "RAPIRA_FUTURE_RESOLVED", "RAPIRA_FUTURE_REJECTED",
    "RAPIRA_FUTURE_AWAIT_RESOLVED", "RAPIRA_FUTURE_AWAIT_REJECTED",
    "RAPIRA_FUTURE_AWAIT_TIMEOUT", "RAPIRA_FUTURE_AWAIT_INTERRUPTED",
    "rapira_future_handle", "rapira_future_init_pending", "rapira_future_init_resolved",
    "zend_argument_type_error",
    "rapira_ce_work_discarded_exception",
    "rapira_ce_otel_scope",
    "rapira_ce_otel_span_kind",
    "rapira_ce_otel_status_code",
    "rapira_ce_otel_status",
    "rapira_ce_otel_event",
    "rapira_ce_otel_link",
    "rapira_ce_otel_span",
    "rapira_has_execution_timers", "rapira_thread_start", "rapira_thread_end",
    "rapira_sapi_getenv", "rapira_flush_failed",
    "rapira_vfs_set_cwd_from_script", "rapira_vfs_get_stat",
    // Each worker reads its dispatcher record. The engine writes the plugin hooks before MINIT.
    "rapira_plugin", "rapira_plugin_hooks",
    "rapira_plugins", "rapira_plugin_count",
    // the FOREACH macros are header-only, so the array walk uses the exported position API
    "zend_hash_internal_pointer_reset_ex", "zend_hash_get_current_key_ex",
    "zend_hash_get_current_data_ex", "zend_hash_move_forward_ex", "HashPosition",
    "IS_NULL", "IS_FALSE", "IS_TRUE", "IS_ARRAY", "IS_REFERENCE",
    // zend_throw_error, zend_value_error and zend_type_error are varargs, so the callers give a fixed format
    "zend_throw_error", "zend_value_error", "zend_type_error", "zend_throw_exception",
    // instanceof_function is inline; only its slow path is exported
    "instanceof_function_slow", "zend_zval_value_name", "IS_OBJECT",
    "zend_hash_index_update",
    // the EG(fake_scope) swap inside zend_update_property initializes readonly props
    "object_init_ex", "zend_update_property",
    // SG, EG, PG and CG are macros that read a thread-local struct on ZTS, so wrapper.c has accessors
    "rapira_sg", "rapira_eg", "rapira_pg", "rapira_cg",
    // A park pauses the execution timer through these functions (module.c). rapira_timer is the native timer type of the build.
    "RAPIRA_TIMER_UNARMED", "RAPIRA_TIMER_PAUSED", "RAPIRA_TIMER_EXPIRED",
    "rapira_timer", "rapira_timer_pause", "rapira_timer_resume",
    "rapira_timer_remaining_ns", "rapira_timer_resume_ns",
    "rapira_timed_out", "rapira_is_cpu_clock",
    // array_init_size is a macro, so wrapper.c has the rapira_array_init shim
    "rapira_array_init",
    // zend_array_is_list is inline, so wrapper.c has the rapira_array_is_list shim
    "rapira_array_is_list",
    // ZVAL_OBJ_COPY is a macro, so wrapper.c has the rapira_zval_enum_case shim
    "rapira_zval_enum_case",
    // zend_hash_str_find_ptr is inline; prop_offset (zend.rs) calls its exported half
    "zend_hash_str_find",
    // for the $_SERVER registration, ZVAL_STRINGL_FAST is a macro, so wrapper.c has the rapira_register_known_stringl and rapira_hash_update_stringl shims
    "rapira_register_known_stringl", "rapira_hash_update_stringl", "zend_hash_extend", "php_import_environment_variables",
    "zend_is_auto_global_str", "zend_hash_update",
    // zend_symtable_str_del is inline; the environment import (env.rs) calls the two exported functions behind it
    "zend_hash_str_del", "zend_hash_index_del",
    // for the slot writes of declared properties (zend.rs), ZVAL_STRINGL and ZVAL_NEW_STR are macros, so wrapper.c has the rapira_zval_stringl and rapira_zval_string_alloc shims
    "zend_property_info", "rapira_zval_stringl", "rapira_zval_string_alloc", "IS_LONG", "IS_DOUBLE", "IS_PROP_UNINIT", "IS_PROP_REINITABLE",
    // zend_symtable_str_update is inline; add_assoc_zval_ex is its exported caller (zend_API.c)
    "add_assoc_zval_ex", "add_next_index_stringl", "add_next_index_object",
    "zval_add_ref",
    "zend_object", "zend_class_entry", "zval_ptr_dtor", // zval_ptr_dtor_nogc is inline-only, so the Rust side uses zval_ptr_dtor
    // zend_string_init is inline-only; the exported interner function pointer covers startup-time strings
    "zend_hash_str_update", "zend_string_init_interned",
    // Each app start empties the realpath cache of PHP. The cache is per thread on ZTS (Zend/zend_virtual_cwd.c).
    "realpath_cache_clean",
    "php_default_post_reader", "php_default_treat_data", "php_default_input_filter",
    "SAPI_HEADER_SENT_SUCCESSFULLY", "SAPI_HEADER_SEND_FAILED", "IS_STRING",
    "E_WARNING", "E_CORE_WARNING", "E_COMPILE_WARNING", "E_USER_WARNING",
    "E_NOTICE", "E_USER_NOTICE", "E_DEPRECATED", "E_USER_DEPRECATED",
    "E_CORE", "E_FATAL_ERRORS", // php-src's own groupings
]
