#include "rapira_sapi_internal.h"

// Returns the permanent string of a name in the table of the pool. For a
// putenv() value it returns NULL and sets value.
extern zend_string *rapira_rs_env_get(const char *name, size_t name_len,
                                      const char **value, size_t *value_len);
// value is a C string, or NULL for a removal.
extern void rapira_rs_env_put(const char *name, size_t name_len,
                              const char *value);

// PHP 8.6 added the NUL byte check to getenv() and putenv().
// https://github.com/php/php-src/commit/701d8a66d327beae2b83d6c7d53711717bec14fb
#if PHP_VERSION_ID >= 80600
#define RAPIRA_PARAM_ENV Z_PARAM_PATH
#define RAPIRA_PARAM_ENV_OR_NULL Z_PARAM_PATH_OR_NULL
#else
#define RAPIRA_PARAM_ENV Z_PARAM_STRING
#define RAPIRA_PARAM_ENV_OR_NULL Z_PARAM_STRING_OR_NULL
#endif

// The getenv callback of this SAPI reads the same table, so both values of
// local_only give the same result.
static ZEND_NAMED_FUNCTION(rapira_getenv) {
    char *name = NULL;
    size_t name_len = 0;
    bool local_only = false;

    ZEND_PARSE_PARAMETERS_START(0, 2)
    Z_PARAM_OPTIONAL
    RAPIRA_PARAM_ENV_OR_NULL(name, name_len)
    Z_PARAM_BOOL(local_only)
    ZEND_PARSE_PARAMETERS_END();
    (void)local_only;

    if (!name) {
        array_init(return_value);
        php_load_environment_variables(return_value);
        return;
    }
    const char *value = NULL;
    size_t value_len = 0;
#if PHP_VERSION_ID < 80600
    name_len = strnlen(name, name_len);
#endif
    zend_string *fixed = rapira_rs_env_get(name, name_len, &value, &value_len);
    if (fixed) {
        RETURN_INTERNED_STR(fixed);
    }
    if (value) {
        RETURN_STRINGL(value, value_len);
    }
    RETURN_FALSE;
}

// A bare name removes the variable. A value starts after the first '=' and can
// be empty.
// https://github.com/php/php-src/blob/php-8.5.11/ext/standard/basic_functions.c#L760-L797
static ZEND_NAMED_FUNCTION(rapira_putenv) {
    char *setting = NULL;
    size_t setting_len = 0;

    ZEND_PARSE_PARAMETERS_START(1, 1)
    RAPIRA_PARAM_ENV(setting, setting_len)
    ZEND_PARSE_PARAMETERS_END();

#if PHP_VERSION_ID < 80600
    setting_len = strnlen(setting, setting_len);
#endif
    if (setting_len == 0 || setting[0] == '=') {
        zend_argument_value_error(1, "must have a valid syntax");
        RETURN_THROWS();
    }
    const char *eq = memchr(setting, '=', setting_len);
    if (eq) {
        rapira_rs_env_put(setting, (size_t)(eq - setting), eq + 1);
    } else {
        rapira_rs_env_put(setting, setting_len, NULL);
    }
    RETURN_TRUE;
}

static void rapira_env_swap(const char *name, size_t len, zif_handler handler) {
    // PHP removes disabled functions from this table.
    // https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_API.c#L3701-L3712
    zend_function *func = zend_hash_str_find_ptr(CG(function_table), name, len);
    if (func != NULL && func->type == ZEND_INTERNAL_FUNCTION) {
        func->internal_function.handler = handler;
    }
}

// The getenv callback of the SAPI. PHP reads it for ${NAME} in INI text. For
// NULL, PHP reads the process environment.
// https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_ini_parser.y#L172-L193
#if PHP_VERSION_ID >= 80700
zend_string *rapira_sapi_getenv(const char *name, size_t name_len) {
    if (name == NULL || name_len == 0) {
        return NULL;
    }
    const char *value = NULL;
    size_t value_len = 0;
    zend_string *fixed = rapira_rs_env_get(name, name_len, &value, &value_len);
    if (fixed != NULL) {
        return fixed;
    }
    return value != NULL ? zend_string_init(value, value_len, false) : NULL;
}
#else
char *rapira_sapi_getenv(const char *name, size_t name_len) {
    if (name == NULL || name_len == 0) {
        return NULL;
    }
    const char *value = NULL;
    size_t value_len = 0;
    zend_string *fixed = rapira_rs_env_get(name, name_len, &value, &value_len);
    if (fixed != NULL) {
        return ZSTR_VAL(fixed);
    }
    return (char *)value;
}
#endif

// Each ZTS thread copies the function table and shares the internal function
// records. https://github.com/php/php-src/blob/php-8.5.11/Zend/zend.c#L718-L721
void rapira_env_install(void) {
    rapira_env_swap(ZEND_STRL("getenv"), rapira_getenv);
    rapira_env_swap(ZEND_STRL("putenv"), rapira_putenv);
}
