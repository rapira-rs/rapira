#include "../../sapi/rapira_sapi.h"
#include "rapira_kv_arginfo.h"

typedef struct {
    uint32_t count;
    zval *storage_memos;
    zend_object std;
} kv_client_obj;

typedef struct {
    uint32_t idx;
    int64_t timeout_us;
    zend_object std;
} kv_storage_obj;

static zend_always_inline kv_client_obj *kv_client_from(zend_object *std) {
    return (kv_client_obj *)((char *)std - offsetof(kv_client_obj, std));
}

static zend_always_inline kv_storage_obj *kv_storage_from(zend_object *std) {
    return (kv_storage_obj *)((char *)std - offsetof(kv_storage_obj, std));
}

void rapira_kv_register_classes(void);
void rapira_kv_rshutdown(void);
void rapira_kv_forget(void);

extern bool rapira_kv_rs_storage_count(uint32_t *out_count);
extern bool rapira_kv_rs_find_storage(const char *name, size_t len,
                                      uint32_t *out_idx);
extern bool rapira_kv_rs_storage_name(uint32_t idx, const char **out_ptr,
                                      size_t *out_len);
extern bool rapira_kv_rs_get(uint32_t idx, int64_t timeout_us, const char *key,
                             size_t key_len, zval *rv);
extern bool rapira_kv_rs_get_many(uint32_t idx, int64_t timeout_us,
                                  HashTable *keys, zval *rv);
extern bool rapira_kv_rs_has(uint32_t idx, int64_t timeout_us, const char *key,
                             size_t key_len, zval *rv);
extern bool rapira_kv_rs_set(uint32_t idx, int64_t timeout_us, const char *key,
                             size_t key_len, const char *val, size_t val_len,
                             int64_t ttl_us, zval *rv);
extern bool rapira_kv_rs_set_many(uint32_t idx, int64_t timeout_us,
                                  HashTable *values, int64_t ttl_us, zval *rv);
extern bool rapira_kv_rs_delete(uint32_t idx, int64_t timeout_us,
                                const char *key, size_t key_len, zval *rv);
extern bool rapira_kv_rs_delete_many(uint32_t idx, int64_t timeout_us,
                                     HashTable *keys, zval *rv);
extern bool rapira_kv_rs_set_ttl(uint32_t idx, int64_t timeout_us,
                                 const char *key, size_t key_len,
                                 int64_t ttl_us, zval *rv);
extern bool rapira_kv_rs_clear(uint32_t idx, int64_t timeout_us, zval *rv);
extern void rapira_kv_rs_clear_scratch(void);

static zend_class_entry *kv_ce_client_iface;
static zend_class_entry *kv_ce_storage_iface;
static zend_class_entry *kv_ce_client;
static zend_class_entry *kv_ce_storage;
zend_class_entry *rapira_kv_ce_no_storage_error;
zend_class_entry *rapira_kv_ce_storage_exception;

static zend_object_handlers kv_client_handlers;
static zend_object_handlers kv_storage_handlers;

// Per-cycle memoized KvClient; RSHUTDOWN releases it and all memoized storages.
ZEND_TLS zval rapira_kv_client_memo;

static void kv_client_free(zend_object *std) {
    kv_client_obj *obj = kv_client_from(std);
    if (obj->storage_memos != NULL) {
        for (uint32_t i = 0; i < obj->count; i++) {
            zval_ptr_dtor(&obj->storage_memos[i]);
        }
        efree(obj->storage_memos);
        obj->storage_memos = NULL;
        obj->count = 0;
    }
    zend_object_std_dtor(std);
}

static HashTable *kv_client_get_gc(zend_object *std, zval **table, int *n) {
    kv_client_obj *obj = kv_client_from(std);
    *table = obj->storage_memos;
    *n = (int)obj->count;
    return NULL;
}

void rapira_kv_register_classes(void) {
    zend_register_functions(NULL, ext_functions, NULL, MODULE_PERSISTENT);

    rapira_kv_ce_no_storage_error =
        register_class_Rapira_Kv_Exception_NoStorageError(zend_ce_error,
                                                          rapira_ce_throwable);
    rapira_kv_ce_storage_exception =
        register_class_Rapira_Kv_Exception_StorageException(
            spl_ce_RuntimeException, rapira_ce_throwable);

    kv_ce_client_iface = register_class_Rapira_Kv_KvClient();
    kv_ce_storage_iface = register_class_Rapira_Kv_KvStorage();

    kv_ce_client =
        register_class_Rapira_Internal_Kv_KvClient(kv_ce_client_iface);
    kv_ce_storage =
        register_class_Rapira_Internal_Kv_KvStorage(kv_ce_storage_iface);

    kv_client_handlers = std_object_handlers;
    kv_client_handlers.clone_obj = NULL;
    kv_client_handlers.offset = offsetof(kv_client_obj, std);
    kv_client_handlers.free_obj = kv_client_free;
    kv_client_handlers.get_gc = kv_client_get_gc;
    kv_ce_client->create_object = rapira_object_create;
    kv_ce_client->default_object_handlers = &kv_client_handlers;

    kv_storage_handlers = std_object_handlers;
    kv_storage_handlers.clone_obj = NULL;
    kv_storage_handlers.offset = offsetof(kv_storage_obj, std);
    kv_ce_storage->create_object = rapira_object_create;
    kv_ce_storage->default_object_handlers = &kv_storage_handlers;
}

void rapira_kv_rshutdown(void) {
    rapira_kv_rs_clear_scratch();
    zval_ptr_dtor(&rapira_kv_client_memo);
    ZVAL_UNDEF(&rapira_kv_client_memo);
}

void rapira_kv_forget(void) {
    rapira_kv_rs_clear_scratch();
    ZVAL_UNDEF(&rapira_kv_client_memo);
}

ZEND_FUNCTION(Rapira_Kv_get_client) {
    ZEND_PARSE_PARAMETERS_NONE();
    uint32_t count = 0;
    if (!rapira_kv_rs_storage_count(&count)) {
        zend_throw_exception(rapira_ce_no_client_error,
                             "KV plugin is not configured", 0);
        RETURN_THROWS();
    }
    if (Z_ISUNDEF(rapira_kv_client_memo)) {
        object_init_ex(&rapira_kv_client_memo, kv_ce_client);
        kv_client_obj *obj = kv_client_from(Z_OBJ(rapira_kv_client_memo));
        obj->storage_memos = count > 0 ? ecalloc(count, sizeof(zval)) : NULL;
        obj->count = count;
    }
    RETURN_COPY(&rapira_kv_client_memo);
}

ZEND_METHOD(Rapira_Internal_Kv_KvClient, getStorage) {
    zend_string *name;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_STR(name)
    ZEND_PARSE_PARAMETERS_END();

    uint32_t idx = 0;
    if (!rapira_kv_rs_find_storage(ZSTR_VAL(name), ZSTR_LEN(name), &idx)) {
        zend_throw_exception_ex(rapira_kv_ce_no_storage_error, 0,
                                "KV storage \"%.*s\" is not configured",
                                (int)ZSTR_LEN(name), ZSTR_VAL(name));
        RETURN_THROWS();
    }

    kv_client_obj *client = kv_client_from(Z_OBJ_P(ZEND_THIS));
    if (client->storage_memos == NULL || idx >= client->count) {
        zend_throw_error(NULL, "KV client is not initialized");
        RETURN_THROWS();
    }
    if (Z_ISUNDEF(client->storage_memos[idx])) {
        object_init_ex(&client->storage_memos[idx], kv_ce_storage);
        kv_storage_from(Z_OBJ(client->storage_memos[idx]))->idx = idx;
    }
    RETURN_COPY(&client->storage_memos[idx]);
}

ZEND_METHOD(Rapira_Internal_Kv_KvClient, getStorageNames) {
    ZEND_PARSE_PARAMETERS_NONE();
    uint32_t count = 0;
    if (!rapira_kv_rs_storage_count(&count)) {
        array_init(return_value);
        return;
    }
    array_init_size(return_value, count);
    for (uint32_t i = 0; i < count; i++) {
        const char *ptr = NULL;
        size_t len = 0;
        if (rapira_kv_rs_storage_name(i, &ptr, &len)) {
            add_next_index_stringl(return_value, ptr, len);
        }
    }
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, name) {
    ZEND_PARSE_PARAMETERS_NONE();
    uint32_t idx = kv_storage_from(Z_OBJ_P(ZEND_THIS))->idx;
    const char *ptr = NULL;
    size_t len = 0;
    if (!rapira_kv_rs_storage_name(idx, &ptr, &len)) {
        zend_throw_error(NULL, "KV storage is not initialized");
        RETURN_THROWS();
    }
    RETURN_STRINGL(ptr, len);
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, withTimeout) {
    zend_long timeout = 0;
    bool timeout_is_null = true;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_LONG_OR_NULL(timeout, timeout_is_null)
    ZEND_PARSE_PARAMETERS_END();

    if (!timeout_is_null && timeout < 1) {
        zend_argument_value_error(1, "must be greater than or equal to 1");
        RETURN_THROWS();
    }
    kv_storage_obj *src = kv_storage_from(Z_OBJ_P(ZEND_THIS));
    object_init_ex(return_value, Z_OBJCE_P(ZEND_THIS));
    kv_storage_obj *dst = kv_storage_from(Z_OBJ_P(return_value));
    dst->idx = src->idx;
    dst->timeout_us = timeout_is_null ? 0 : (int64_t)timeout;
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, get) {
    zend_string *key;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_STR(key)
    ZEND_PARSE_PARAMETERS_END();

    if (ZSTR_LEN(key) == 0) {
        zend_argument_value_error(1, "must not be empty");
        RETURN_THROWS();
    }
    kv_storage_obj *storage = kv_storage_from(Z_OBJ_P(ZEND_THIS));
    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_kv_rs_get(storage->idx, storage->timeout_us, ZSTR_VAL(key),
                         ZSTR_LEN(key), return_value),
        "get");
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, getMany) {
    HashTable *keys;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_ARRAY_HT(keys)
    ZEND_PARSE_PARAMETERS_END();

    kv_storage_obj *storage = kv_storage_from(Z_OBJ_P(ZEND_THIS));
    RAPIRA_RETURN_THROWS_UNLESS(rapira_kv_rs_get_many(storage->idx,
                                                      storage->timeout_us, keys,
                                                      return_value),
                                "getMany");
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, has) {
    zend_string *key;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_STR(key)
    ZEND_PARSE_PARAMETERS_END();

    if (ZSTR_LEN(key) == 0) {
        zend_argument_value_error(1, "must not be empty");
        RETURN_THROWS();
    }
    kv_storage_obj *storage = kv_storage_from(Z_OBJ_P(ZEND_THIS));
    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_kv_rs_has(storage->idx, storage->timeout_us, ZSTR_VAL(key),
                         ZSTR_LEN(key), return_value),
        "has");
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, set) {
    zend_string *key;
    zend_string *value;
    zend_long ttl = 0;
    bool ttl_is_null = true;
    ZEND_PARSE_PARAMETERS_START(2, 3)
    Z_PARAM_STR(key)
    Z_PARAM_STR(value)
    Z_PARAM_OPTIONAL
    Z_PARAM_LONG_OR_NULL(ttl, ttl_is_null)
    ZEND_PARSE_PARAMETERS_END();

    if (ZSTR_LEN(key) == 0) {
        zend_argument_value_error(1, "must not be empty");
        RETURN_THROWS();
    }
    if (!ttl_is_null && ttl < 1) {
        zend_argument_value_error(3, "must be greater than or equal to 1");
        RETURN_THROWS();
    }
    kv_storage_obj *storage = kv_storage_from(Z_OBJ_P(ZEND_THIS));
    int64_t ttl_us = ttl_is_null ? 0 : (int64_t)ttl;
    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_kv_rs_set(storage->idx, storage->timeout_us, ZSTR_VAL(key),
                         ZSTR_LEN(key), ZSTR_VAL(value), ZSTR_LEN(value),
                         ttl_us, return_value),
        "set");
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, setMany) {
    HashTable *values;
    zend_long ttl = 0;
    bool ttl_is_null = true;
    ZEND_PARSE_PARAMETERS_START(1, 2)
    Z_PARAM_ARRAY_HT(values)
    Z_PARAM_OPTIONAL
    Z_PARAM_LONG_OR_NULL(ttl, ttl_is_null)
    ZEND_PARSE_PARAMETERS_END();

    if (!ttl_is_null && ttl < 1) {
        zend_argument_value_error(2, "must be greater than or equal to 1");
        RETURN_THROWS();
    }
    kv_storage_obj *storage = kv_storage_from(Z_OBJ_P(ZEND_THIS));
    int64_t ttl_us = ttl_is_null ? 0 : (int64_t)ttl;
    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_kv_rs_set_many(storage->idx, storage->timeout_us, values, ttl_us,
                              return_value),
        "setMany");
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, delete) {
    zend_string *key;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_STR(key)
    ZEND_PARSE_PARAMETERS_END();

    if (ZSTR_LEN(key) == 0) {
        zend_argument_value_error(1, "must not be empty");
        RETURN_THROWS();
    }
    kv_storage_obj *storage = kv_storage_from(Z_OBJ_P(ZEND_THIS));
    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_kv_rs_delete(storage->idx, storage->timeout_us, ZSTR_VAL(key),
                            ZSTR_LEN(key), return_value),
        "delete");
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, deleteMany) {
    HashTable *keys;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_ARRAY_HT(keys)
    ZEND_PARSE_PARAMETERS_END();

    kv_storage_obj *storage = kv_storage_from(Z_OBJ_P(ZEND_THIS));
    RAPIRA_RETURN_THROWS_UNLESS(rapira_kv_rs_delete_many(storage->idx,
                                                         storage->timeout_us,
                                                         keys, return_value),
                                "deleteMany");
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, setTtl) {
    zend_string *key;
    zend_long ttl = 0;
    bool ttl_is_null = true;
    ZEND_PARSE_PARAMETERS_START(2, 2)
    Z_PARAM_STR(key)
    Z_PARAM_LONG_OR_NULL(ttl, ttl_is_null)
    ZEND_PARSE_PARAMETERS_END();

    if (ZSTR_LEN(key) == 0) {
        zend_argument_value_error(1, "must not be empty");
        RETURN_THROWS();
    }
    if (!ttl_is_null && ttl < 1) {
        zend_argument_value_error(2, "must be greater than or equal to 1");
        RETURN_THROWS();
    }
    kv_storage_obj *storage = kv_storage_from(Z_OBJ_P(ZEND_THIS));
    int64_t ttl_us = ttl_is_null ? 0 : (int64_t)ttl;
    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_kv_rs_set_ttl(storage->idx, storage->timeout_us, ZSTR_VAL(key),
                             ZSTR_LEN(key), ttl_us, return_value),
        "setTtl");
}

ZEND_METHOD(Rapira_Internal_Kv_KvStorage, clear) {
    ZEND_PARSE_PARAMETERS_NONE();
    kv_storage_obj *storage = kv_storage_from(Z_OBJ_P(ZEND_THIS));
    RAPIRA_RETURN_THROWS_UNLESS(
        rapira_kv_rs_clear(storage->idx, storage->timeout_us, return_value),
        "clear");
}
