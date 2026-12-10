/* This is a generated file, edit rapira_temporal.stub.php instead.
 * Stub hash: 3cd04e5552128370e36972c8b946beb53391e2b4 */

ZEND_BEGIN_ARG_INFO_EX(arginfo_class_Temporal_Internal_Bridge_RpcException___construct, 0, 0, 1)
	ZEND_ARG_TYPE_INFO(0, grpcCode, IS_LONG, 0)
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, message, IS_STRING, 0, "\'\'")
	ZEND_ARG_TYPE_INFO_WITH_DEFAULT_VALUE(0, detailsBytes, IS_STRING, 0, "\'\'")
	ZEND_ARG_OBJ_INFO_WITH_DEFAULT_VALUE(0, previous, Throwable, 1, "null")
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_class_Temporal_Internal_Bridge_Runtime___construct, 0, 0, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_OBJ_INFO_EX(arginfo_class_Temporal_Internal_Bridge_Runtime_default, 0, 0, Temporal\\Internal\\Bridge\\Runtime, 0)
ZEND_END_ARG_INFO()

#define arginfo_class_Temporal_Internal_Bridge_Runtime_create arginfo_class_Temporal_Internal_Bridge_Runtime_default

ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_class_Temporal_Internal_Bridge_Runtime_isShutdownRequested, 0, 0, _IS_BOOL, 0)
ZEND_END_ARG_INFO()

ZEND_METHOD(Temporal_Internal_Bridge_RpcException, __construct);
ZEND_FUNCTION(rapira_sapi_host_created);
ZEND_METHOD(Temporal_Internal_Bridge_Runtime, default);
ZEND_METHOD(Temporal_Internal_Bridge_Runtime, create);
ZEND_METHOD(Temporal_Internal_Bridge_Runtime, isShutdownRequested);

static const zend_function_entry class_Temporal_Internal_Bridge_RpcException_methods[] = {
	ZEND_ME(Temporal_Internal_Bridge_RpcException, __construct, arginfo_class_Temporal_Internal_Bridge_RpcException___construct, ZEND_ACC_PUBLIC)
	ZEND_FE_END
};

static const zend_function_entry class_Temporal_Internal_Bridge_Runtime_methods[] = {
	ZEND_RAW_FENTRY("__construct", zif_rapira_sapi_host_created, arginfo_class_Temporal_Internal_Bridge_Runtime___construct, ZEND_ACC_PRIVATE, NULL, NULL)
	ZEND_ME(Temporal_Internal_Bridge_Runtime, default, arginfo_class_Temporal_Internal_Bridge_Runtime_default, ZEND_ACC_PUBLIC|ZEND_ACC_STATIC)
	ZEND_ME(Temporal_Internal_Bridge_Runtime, create, arginfo_class_Temporal_Internal_Bridge_Runtime_create, ZEND_ACC_PUBLIC|ZEND_ACC_STATIC)
	ZEND_ME(Temporal_Internal_Bridge_Runtime, isShutdownRequested, arginfo_class_Temporal_Internal_Bridge_Runtime_isShutdownRequested, ZEND_ACC_PUBLIC)
	ZEND_FE_END
};

static zend_class_entry *register_class_Temporal_Internal_Bridge_BridgeException(zend_class_entry *class_entry_RuntimeException)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Temporal\\Internal\\Bridge", "BridgeException", NULL);
	class_entry = zend_register_internal_class_with_flags(&ce, class_entry_RuntimeException, 0);

	return class_entry;
}

static zend_class_entry *register_class_Temporal_Internal_Bridge_RpcException(zend_class_entry *class_entry_Temporal_Internal_Bridge_BridgeException)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Temporal\\Internal\\Bridge", "RpcException", class_Temporal_Internal_Bridge_RpcException_methods);
	class_entry = zend_register_internal_class_with_flags(&ce, class_entry_Temporal_Internal_Bridge_BridgeException, 0);

	zval property_grpcCode_default_value;
	ZVAL_UNDEF(&property_grpcCode_default_value);
	zend_string *property_grpcCode_name = zend_string_init("grpcCode", sizeof("grpcCode") - 1, true);
	zend_declare_typed_property(class_entry, property_grpcCode_name, &property_grpcCode_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_LONG));
	zend_string_release_ex(property_grpcCode_name, true);

	zval property_detailsBytes_default_value;
	ZVAL_UNDEF(&property_detailsBytes_default_value);
	zend_string *property_detailsBytes_name = zend_string_init("detailsBytes", sizeof("detailsBytes") - 1, true);
	zend_declare_typed_property(class_entry, property_detailsBytes_name, &property_detailsBytes_default_value, ZEND_ACC_PUBLIC|ZEND_ACC_READONLY, NULL, (zend_type) ZEND_TYPE_INIT_MASK(MAY_BE_STRING));
	zend_string_release_ex(property_detailsBytes_name, true);

	return class_entry;
}

static zend_class_entry *register_class_Temporal_Internal_Bridge_DeadlockError(zend_class_entry *class_entry_Error)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Temporal\\Internal\\Bridge", "DeadlockError", NULL);
	class_entry = zend_register_internal_class_with_flags(&ce, class_entry_Error, 0);

	return class_entry;
}

static zend_class_entry *register_class_Temporal_Internal_Bridge_Runtime(void)
{
	zend_class_entry ce, *class_entry;

	INIT_NS_CLASS_ENTRY(ce, "Temporal\\Internal\\Bridge", "Runtime", class_Temporal_Internal_Bridge_Runtime_methods);
	class_entry = zend_register_internal_class_with_flags(&ce, NULL, ZEND_ACC_FINAL|ZEND_ACC_NO_DYNAMIC_PROPERTIES|ZEND_ACC_NOT_SERIALIZABLE);

	return class_entry;
}
