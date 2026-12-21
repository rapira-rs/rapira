/* This is a generated file, edit rapira_kv.stub.php instead.
 * Stub hash: 75820f02934b9dfc81662c097b2a54ffd484c25a */

ZEND_BEGIN_ARG_WITH_RETURN_OBJ_INFO_EX(arginfo_Rapira_Kv_get_client, 0, 0, Rapira\\Kv\\KvClient, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_OBJ_INFO_EX(arginfo_class_Rapira_Kv_KvClient_getStorage, 0, 1, Rapira\\Kv\\KvStorage, 0)
	ZEND_ARG_TYPE_INFO(0, name, IS_STRING, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_class_Rapira_Kv_KvClient_getStorageNames, 0, 0, IS_ARRAY, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_class_Rapira_Kv_KvStorage_name, 0, 0, IS_STRING, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_class_Rapira_Kv_KvStorage_withTimeout, 0, 1, IS_STATIC, 0)
	ZEND_ARG_TYPE_INFO(0, timeout, IS_LONG, 1)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_OBJ_INFO_EX(arginfo_class_Rapira_Kv_KvStorage_get, 0, 1, Rapira\\Future, 0)
	ZEND_ARG_TYPE_INFO(0, key, IS_STRING, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_OBJ_INFO_EX(arginfo_class_Rapira_Kv_KvStorage_getMany, 0, 1, Rapira\\Future, 0)
	ZEND_ARG_TYPE_INFO(0, keys, IS_ARRAY, 0)
ZEND_END_ARG_INFO()

#define arginfo_class_Rapira_Kv_KvStorage_has arginfo_class_Rapira_Kv_KvStorage_get

ZEND_BEGIN_ARG_WITH_RETURN_OBJ_INFO_EX(arginfo_class_Rapira_Kv_KvStorage_set, 0, 2, Rapira\\Future, 0)
	ZEND_ARG_TYPE_INFO(0, key, IS_STRING, 0)
	ZEND_ARG_TYPE_INFO(0, value, IS_STRING, 0)
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, ttl, IS_LONG, 1, "null")
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_OBJ_INFO_EX(arginfo_class_Rapira_Kv_KvStorage_setMany, 0, 1, Rapira\\Future, 0)
	ZEND_ARG_TYPE_INFO(0, values, IS_ARRAY, 0)
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, ttl, IS_LONG, 1, "null")
ZEND_END_ARG_INFO()

#define arginfo_class_Rapira_Kv_KvStorage_delete arginfo_class_Rapira_Kv_KvStorage_get

#define arginfo_class_Rapira_Kv_KvStorage_deleteMany arginfo_class_Rapira_Kv_KvStorage_getMany

ZEND_BEGIN_ARG_WITH_RETURN_OBJ_INFO_EX(arginfo_class_Rapira_Kv_KvStorage_setTtl, 0, 2, Rapira\\Future, 0)
	ZEND_ARG_TYPE_INFO(0, key, IS_STRING, 0)
	ZEND_ARG_TYPE_INFO(0, ttl, IS_LONG, 1)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_OBJ_INFO_EX(arginfo_class_Rapira_Kv_KvStorage_clear, 0, 0, Rapira\\Future, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_class_Rapira_Internal_Kv_KvClient___construct, 0, 0, 0)
ZEND_END_ARG_INFO()

#define arginfo_class_Rapira_Internal_Kv_KvClient_getStorage arginfo_class_Rapira_Kv_KvClient_getStorage

#define arginfo_class_Rapira_Internal_Kv_KvClient_getStorageNames arginfo_class_Rapira_Kv_KvClient_getStorageNames

#define arginfo_class_Rapira_Internal_Kv_KvStorage___construct arginfo_class_Rapira_Internal_Kv_KvClient___construct

#define arginfo_class_Rapira_Internal_Kv_KvStorage_name arginfo_class_Rapira_Kv_KvStorage_name

#define arginfo_class_Rapira_Internal_Kv_KvStorage_withTimeout arginfo_class_Rapira_Kv_KvStorage_withTimeout

#define arginfo_class_Rapira_Internal_Kv_KvStorage_get arginfo_class_Rapira_Kv_KvStorage_get

#define arginfo_class_Rapira_Internal_Kv_KvStorage_getMany arginfo_class_Rapira_Kv_KvStorage_getMany

#define arginfo_class_Rapira_Internal_Kv_KvStorage_has arginfo_class_Rapira_Kv_KvStorage_get

#define arginfo_class_Rapira_Internal_Kv_KvStorage_set arginfo_class_Rapira_Kv_KvStorage_set

#define arginfo_class_Rapira_Internal_Kv_KvStorage_setMany arginfo_class_Rapira_Kv_KvStorage_setMany

#define arginfo_class_Rapira_Internal_Kv_KvStorage_delete arginfo_class_Rapira_Kv_KvStorage_get

#define arginfo_class_Rapira_Internal_Kv_KvStorage_deleteMany arginfo_class_Rapira_Kv_KvStorage_getMany

#define arginfo_class_Rapira_Internal_Kv_KvStorage_setTtl arginfo_class_Rapira_Kv_KvStorage_setTtl

#define arginfo_class_Rapira_Internal_Kv_KvStorage_clear arginfo_class_Rapira_Kv_KvStorage_clear

ZEND_FUNCTION(Rapira_Kv_get_client);
ZEND_FUNCTION(rapira_sapi_host_created);
ZEND_METHOD(Rapira_Internal_Kv_KvClient, getStorage);
ZEND_METHOD(Rapira_Internal_Kv_KvClient, getStorageNames);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, name);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, withTimeout);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, get);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, getMany);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, has);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, set);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, setMany);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, delete);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, deleteMany);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, setTtl);
ZEND_METHOD(Rapira_Internal_Kv_KvStorage, clear);

static const zend_function_entry ext_functions[] = {
	ZEND_RAW_FENTRY(ZEND_NS_NAME("Rapira\\Kv", "get_client"), zif_Rapira_Kv_get_client, arginfo_Rapira_Kv_get_client, 0, NULL, NULL)
	ZEND_FE_END
};

static const zend_function_entry class_Rapira_Kv_KvClient_methods[] = {
	ZEND_RAW_FENTRY("getStorage", NULL, arginfo_class_Rapira_Kv_KvClient_getStorage, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("getStorageNames", NULL, arginfo_class_Rapira_Kv_KvClient_getStorageNames, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_FE_END
};

static const zend_function_entry class_Rapira_Kv_KvStorage_methods[] = {
	ZEND_RAW_FENTRY("name", NULL, arginfo_class_Rapira_Kv_KvStorage_name, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("withTimeout", NULL, arginfo_class_Rapira_Kv_KvStorage_withTimeout, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("get", NULL, arginfo_class_Rapira_Kv_KvStorage_get, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("getMany", NULL, arginfo_class_Rapira_Kv_KvStorage_getMany, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("has", NULL, arginfo_class_Rapira_Kv_KvStorage_has, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("set", NULL, arginfo_class_Rapira_Kv_KvStorage_set, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("setMany", NULL, arginfo_class_Rapira_Kv_KvStorage_setMany, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("delete", NULL, arginfo_class_Rapira_Kv_KvStorage_delete, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("deleteMany", NULL, arginfo_class_Rapira_Kv_KvStorage_deleteMany, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("setTtl", NULL, arginfo_class_Rapira_Kv_KvStorage_setTtl, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_RAW_FENTRY("clear", NULL, arginfo_class_Rapira_Kv_KvStorage_clear, ZEND_ACC_PUBLIC|ZEND_ACC_ABSTRACT, NULL, NULL)
	ZEND_FE_END
};

static const zend_function_entry class_Rapira_Internal_Kv_KvClient_methods[] = {
	ZEND_RAW_FENTRY("__construct", zif_rapira_sapi_host_created, arginfo_class_Rapira_Internal_Kv_KvClient___construct, ZEND_ACC_PRIVATE, NULL, NULL)
	ZEND_ME(Rapira_Internal_Kv_KvClient, getStorage, arginfo_class_Rapira_Internal_Kv_KvClient_getStorage, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvClient, getStorageNames, arginfo_class_Rapira_Internal_Kv_KvClient_getStorageNames, ZEND_ACC_PUBLIC)
	ZEND_FE_END
};

static const zend_function_entry class_Rapira_Internal_Kv_KvStorage_methods[] = {
	ZEND_RAW_FENTRY("__construct", zif_rapira_sapi_host_created, arginfo_class_Rapira_Internal_Kv_KvStorage___construct, ZEND_ACC_PRIVATE, NULL, NULL)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, name, arginfo_class_Rapira_Internal_Kv_KvStorage_name, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, withTimeout, arginfo_class_Rapira_Internal_Kv_KvStorage_withTimeout, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, get, arginfo_class_Rapira_Internal_Kv_KvStorage_get, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, getMany, arginfo_class_Rapira_Internal_Kv_KvStorage_getMany, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, has, arginfo_class_Rapira_Internal_Kv_KvStorage_has, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, set, arginfo_class_Rapira_Internal_Kv_KvStorage_set, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, setMany, arginfo_class_Rapira_Internal_Kv_KvStorage_setMany, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, delete, arginfo_class_Rapira_Internal_Kv_KvStorage_delete, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, deleteMany, arginfo_class_Rapira_Internal_Kv_KvStorage_deleteMany, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, setTtl, arginfo_class_Rapira_Internal_Kv_KvStorage_setTtl, ZEND_ACC_PUBLIC)
	ZEND_ME(Rapira_Internal_Kv_KvStorage, clear, arginfo_class_Rapira_Internal_Kv_KvStorage_clear, ZEND_ACC_PUBLIC)
	ZEND_FE_END
};

static zend_class_entry *register_class_Rapira_Kv_KvClient(void)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\Kv", "KvClient", class_Rapira_Kv_KvClient_methods);
	class_entry = zend_register_internal_interface(&ce);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_Kv_KvStorage(void)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\Kv", "KvStorage", class_Rapira_Kv_KvStorage_methods);
	class_entry = zend_register_internal_interface(&ce);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_Kv_Exception_NoStorageError(zend_class_entry *class_entry_Error, zend_class_entry *class_entry_Rapira_Exception_RapiraThrowable)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\Kv\\Exception", "NoStorageError", NULL);
	class_entry = zend_register_internal_class_with_flags(&ce, class_entry_Error, 0);
	zend_class_implements(class_entry, 1, class_entry_Rapira_Exception_RapiraThrowable);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_Kv_Exception_StorageException(zend_class_entry *class_entry_RuntimeException, zend_class_entry *class_entry_Rapira_Exception_RapiraThrowable)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\Kv\\Exception", "StorageException", NULL);
	class_entry = zend_register_internal_class_with_flags(&ce, class_entry_RuntimeException, 0);
	zend_class_implements(class_entry, 1, class_entry_Rapira_Exception_RapiraThrowable);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_Internal_Kv_KvClient(zend_class_entry *class_entry_Rapira_Kv_KvClient)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\Internal\\Kv", "KvClient", class_Rapira_Internal_Kv_KvClient_methods);
	class_entry = zend_register_internal_class_with_flags(&ce, NULL, ZEND_ACC_FINAL|ZEND_ACC_NO_DYNAMIC_PROPERTIES|ZEND_ACC_NOT_SERIALIZABLE);
	zend_class_implements(class_entry, 1, class_entry_Rapira_Kv_KvClient);

	return class_entry;
}

static zend_class_entry *register_class_Rapira_Internal_Kv_KvStorage(zend_class_entry *class_entry_Rapira_Kv_KvStorage)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Rapira\\Internal\\Kv", "KvStorage", class_Rapira_Internal_Kv_KvStorage_methods);
	class_entry = zend_register_internal_class_with_flags(&ce, NULL, ZEND_ACC_FINAL|ZEND_ACC_NO_DYNAMIC_PROPERTIES|ZEND_ACC_NOT_SERIALIZABLE);
	zend_class_implements(class_entry, 1, class_entry_Rapira_Kv_KvStorage);

	return class_entry;
}
