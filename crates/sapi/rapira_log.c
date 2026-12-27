#include "rapira_sapi_internal.h"

#include <Zend/zend_smart_str.h>
#include <ext/json/php_json.h>
#include <math.h>

extern bool rapira_rs_log_enabled(zend_object *level);
extern void rapira_rs_log_call(zend_string *message, zend_object *level,
                               zend_string *context);

static void log_value(zval *out, zval *value, zend_refcounted **path,
                      size_t depth);

static void log_clear_exception(void) {
    if (EG(exception) && !zend_is_unwind_exit(EG(exception)) &&
        !zend_is_graceful_exit(EG(exception))) {
        zend_clear_exception();
    }
}

// Throwable stores the diagnostic fields in private properties.
static void log_throwable(zval *out, zend_object *obj, zend_refcounted **path,
                          size_t depth, int chain_depth) {
    array_init_size(out, 6);
    add_assoc_str(out, "class", zend_string_copy(obj->ce->name));
    zend_class_entry *base = zend_get_exception_base(obj);
    static const char *const names[] = {"message", "code", "file", "line",
                                        "previous"};
    for (size_t i = 0; i < (chain_depth > 0 ? 5 : 4); i++) {
        const char *key = names[i];
        zval tmp;
        ZVAL_UNDEF(&tmp);
        zval *prop =
            zend_read_property(base, obj, key, strlen(key), true, &tmp);
        log_clear_exception();
        if (EG(exception)) {
            zval_ptr_dtor(&tmp);
            break;
        }
        if (i < 4) {
            zval input, normalized;
            ZVAL_COPY_DEREF(&input, prop);
            log_value(&normalized, &input, path, depth + 1);
            zval_ptr_dtor(&input);
            log_clear_exception();
            if (EG(exception)) {
                zval_ptr_dtor(&normalized);
                zval_ptr_dtor(&tmp);
                break;
            }
            add_assoc_zval(out, key, &normalized);
        } else {
            ZVAL_DEREF(prop);
            if (Z_TYPE_P(prop) == IS_OBJECT &&
                instanceof_function(Z_OBJCE_P(prop), zend_ce_throwable) &&
                depth + 1 < PHP_JSON_PARSER_DEFAULT_DEPTH) {
                zend_object *prev = Z_OBJ_P(prop);
                bool seen = false;
                for (size_t j = 0; j <= depth; j++) {
                    if (path[j] == (zend_refcounted *)prev) {
                        seen = true;
                        break;
                    }
                }
                if (!seen) {
                    GC_ADDREF(prev);
                    path[depth + 1] = (zend_refcounted *)prev;
                    zval nested;
                    log_throwable(&nested, prev, path, depth + 1,
                                  chain_depth - 1);
                    OBJ_RELEASE(prev);
                    log_clear_exception();
                    if (EG(exception)) {
                        zval_ptr_dtor(&nested);
                        zval_ptr_dtor(&tmp);
                        break;
                    }
                    add_assoc_zval(out, key, &nested);
                }
            }
        }
        zval_ptr_dtor(&tmp);
    }
}

// PHP_JSON_PARTIAL_OUTPUT_ON_ERROR encodes non-finite numbers and pure enums
// as 0 instead of null. Normalize them to null in a private copy first.
static void log_value(zval *out, zval *value, zend_refcounted **path,
                      size_t depth) {
    ZVAL_NULL(out);
    if (depth == PHP_JSON_PARSER_DEFAULT_DEPTH || EG(exception))
        return;
    if (Z_TYPE_P(value) != IS_ARRAY && Z_TYPE_P(value) != IS_OBJECT) {
        if (Z_TYPE_P(value) != IS_DOUBLE || isfinite(Z_DVAL_P(value))) {
            ZVAL_COPY(out, value);
        }
        return;
    }
    for (size_t i = 0; i < depth; i++) {
        if (path[i] == Z_COUNTED_P(value))
            return;
    }
    path[depth] = Z_COUNTED_P(value);

    zend_object *obj = Z_TYPE_P(value) == IS_OBJECT ? Z_OBJ_P(value) : NULL;
    if (obj && depth == 1 && instanceof_function(obj->ce, zend_ce_throwable)) {
        log_throwable(out, obj, path, depth, 4);
        return;
    }
    if (obj && instanceof_function(obj->ce, php_json_serializable_ce)) {
        uint32_t *guard = zend_get_recursion_guard(obj);
        if (ZEND_GUARD_IS_RECURSIVE(guard, JSON))
            return;
        ZEND_GUARD_PROTECT_RECURSION(guard, JSON);
        zval result;
        ZVAL_UNDEF(&result);
        zend_call_method_with_0_params(obj, obj->ce, NULL, "jsonserialize",
                                       &result);
        log_clear_exception();
        if (EG(exception)) {
            ZEND_GUARD_UNPROTECT_RECURSION(guard, JSON);
            zval_ptr_dtor(&result);
            return;
        }
        bool self = Z_TYPE(result) == IS_OBJECT && Z_OBJ(result) == obj;
        if (!self && !Z_ISUNDEF(result)) {
            zval data;
            ZVAL_COPY_DEREF(&data, &result);
            log_value(out, &data, path, depth + 1);
            zval_ptr_dtor(&data);
            log_clear_exception();
        }
        ZEND_GUARD_UNPROTECT_RECURSION(guard, JSON);
        zval_ptr_dtor(&result);
        if (!self || EG(exception))
            return;
    } else if (obj && (obj->ce->ce_flags & ZEND_ACC_ENUM)) {
        if (obj->ce->enum_backing_type != IS_UNDEF)
            ZVAL_COPY(out, value);
        return;
    }

    if (!obj) {
        // Copy an array only when its first entry needs a replacement.
        ZVAL_COPY(out, value);
        zend_ulong index;
        zend_string *key;
        zval *entry;
        ZEND_HASH_FOREACH_KEY_VAL(Z_ARRVAL_P(value), index, key, entry) {
            if (!Z_ISREF_P(entry) && Z_TYPE_P(entry) != IS_ARRAY &&
                Z_TYPE_P(entry) != IS_OBJECT &&
                !(Z_TYPE_P(entry) == IS_DOUBLE && !isfinite(Z_DVAL_P(entry)))) {
                continue;
            }
            zval input, normalized;
            ZVAL_COPY_DEREF(&input, entry);
            log_value(&normalized, &input, path, depth + 1);
            zval_ptr_dtor(&input);
            log_clear_exception();
            if (EG(exception)) {
                zval_ptr_dtor(&normalized);
                break;
            }
            if ((Z_TYPE_P(entry) == IS_ARRAY &&
                 Z_TYPE(normalized) == IS_ARRAY &&
                 Z_ARRVAL_P(entry) == Z_ARRVAL(normalized)) ||
                (Z_TYPE_P(entry) == IS_OBJECT &&
                 Z_TYPE(normalized) == IS_OBJECT &&
                 Z_OBJ_P(entry) == Z_OBJ(normalized))) {
                zval_ptr_dtor(&normalized);
                continue;
            }
            SEPARATE_ARRAY(out);
            if (key)
                zend_hash_update(Z_ARRVAL_P(out), key, &normalized);
            else
                zend_hash_index_update(Z_ARRVAL_P(out), index, &normalized);
        }
        ZEND_HASH_FOREACH_END();
        return;
    }

    HashTable *source = zend_get_properties_for(value, ZEND_PROP_PURPOSE_JSON);
    if (source == NULL || EG(exception)) {
        if (source != NULL) {
            zend_release_properties(source);
        }
        log_clear_exception();
        return;
    }
    if (zend_hash_num_elements(source) == 0) {
        zend_release_properties(source);
        object_init(out);
        return;
    }
    // Snapshot properties before hooks run, then normalize public entries in
    // place and remove private or write-only entries so IS_PTR slots never
    // reach stdClass->properties.
    HashTable *copy = zend_array_dup(source);
    zend_release_properties(source);
    zend_ulong index;
    zend_string *key;
    zval *entry;
    ZEND_HASH_FOREACH_KEY_VAL(copy, index, key, entry) {
        if (key != NULL && ZSTR_LEN(key) > 0 && ZSTR_VAL(key)[0] == '\0') {
            zend_hash_del(copy, key);
            log_clear_exception();
            if (EG(exception)) {
                break;
            }
            continue;
        }
        if (Z_TYPE_P(entry) != IS_PTR && !Z_ISREF_P(entry) &&
            Z_TYPE_P(entry) != IS_ARRAY && Z_TYPE_P(entry) != IS_OBJECT &&
            !(Z_TYPE_P(entry) == IS_DOUBLE && !isfinite(Z_DVAL_P(entry)))) {
            continue;
        }
        zval tmp, input, normalized;
        ZVAL_UNDEF(&tmp);
        zval *data = entry;
        if (Z_TYPE_P(data) == IS_PTR) {
            zend_property_info *info = Z_PTR_P(data);
            if ((info->flags & ZEND_ACC_VIRTUAL) &&
                !info->hooks[ZEND_PROPERTY_HOOK_GET]) {
                if (key != NULL) {
                    zend_hash_del(copy, key);
                } else {
                    zend_hash_index_del(copy, index);
                }
                continue;
            }
            data = zend_read_property_ex(info->ce, obj, info->name, true, &tmp);
            log_clear_exception();
            if (EG(exception)) {
                zval_ptr_dtor(&tmp);
                break;
            }
        }
        ZVAL_COPY_DEREF(&input, data);
        log_value(&normalized, &input, path, depth + 1);
        zval_ptr_dtor(&input);
        zval_ptr_dtor(&tmp);
        log_clear_exception();
        if (EG(exception)) {
            zval_ptr_dtor(&normalized);
            break;
        }
        zval old = *entry;
        ZVAL_COPY_VALUE(entry, &normalized);
        zval_ptr_dtor(&old);
        log_clear_exception();
        if (EG(exception)) {
            break;
        }
    }
    ZEND_HASH_FOREACH_END();
    if (EG(exception)) {
        zend_array_destroy(copy);
        return;
    }
    ZVAL_ARR(out, copy);
    convert_to_object(out);
}

ZEND_FUNCTION(Rapira_log) {
    zend_string *message = NULL;
    zval *level = NULL;
    HashTable *context = NULL;
    ZEND_PARSE_PARAMETERS_START(1, 3)
    Z_PARAM_STR(message)
    Z_PARAM_OPTIONAL
    // the log level is a PHP enum, so ZPP parses it as an object of that class
    Z_PARAM_OBJECT_OF_CLASS(level, rapira_ce_log_level)
    Z_PARAM_ARRAY_HT(context)
    ZEND_PARSE_PARAMETERS_END();

    zend_object *severity = level ? Z_OBJ_P(level) : NULL;
    smart_str buf = {0};
    if (context && zend_hash_num_elements(context)) {
        if (!rapira_rs_log_enabled(severity))
            return;
        zend_refcounted *path[PHP_JSON_PARSER_DEFAULT_DEPTH];
        zval input, normalized;
        ZVAL_ARR(&input, context);
        log_value(&normalized, &input, path, 0);
        log_clear_exception();
        if (EG(exception)) {
            zval_ptr_dtor(&normalized);
            RETURN_THROWS();
        }
        php_json_encode(&buf, &normalized, PHP_JSON_PARTIAL_OUTPUT_ON_ERROR);
        zval_ptr_dtor(&normalized);
        log_clear_exception();
        if (EG(exception)) {
            smart_str_free(&buf);
            RETURN_THROWS();
        }
    }
    rapira_rs_log_call(message, severity, buf.s);
    smart_str_free(&buf);
}
