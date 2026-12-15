//! The constructor of the value class Metadata. Its rules share `call::printable` and `call::is_binary` with the protocol code.

use std::ffi::c_char;
use std::fmt::NumBuffer;

use rapira_sapi::callbacks::guard;
use rapira_sapi::{HashTable, IS_ARRAY, IS_STRING, rapira_array_is_list, zend, zend_object, zval};

unsafe extern "C" {
    fn rapira_grpc_metadata_type_error(key: *const c_char, len: usize);
    fn rapira_grpc_metadata_value_error(key: *const c_char, len: usize);
}

/// Throws and returns false on the first entry that breaks the Metadata rules. The checks follow the order of the contract's constructor body: the key is non-empty lower-case ASCII, it maps to a list, and each value is a string, printable ASCII (0x20-0x7E) under a key without the `-bin` suffix.
/// A canonical decimal key such as "123" is an int key in a PHP array; its decimal text passes the key rule and has no `-bin` suffix.
/// # Safety
/// `ht` is a live array. Its entries stay ZPP-owned.
unsafe fn metadata_valid(ht: *mut HashTable) -> bool {
    unsafe {
        for zend::Entry { key, val: list } in zend::entries(ht) {
            let mut num_text = NumBuffer::new();
            let key = match key {
                zend::Key::Str(s) => zend::zstr_bytes(s),
                zend::Key::Index(n) => (n as i64).format_into(&mut num_text).as_bytes(),
            };
            if key.is_empty() || !key.iter().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
                zend::throw_value_error(c"a metadata key must be non-empty lower-case ASCII");
                return false;
            }
            if zend::zval_type(list) != IS_ARRAY || !rapira_array_is_list((*list).value.arr) {
                rapira_grpc_metadata_type_error(key.as_ptr().cast(), key.len());
                return false;
            }
            let binary = crate::call::is_binary(key);
            for zend::Entry { val: item, .. } in zend::entries((*list).value.arr) {
                if zend::zval_type(item) != IS_STRING {
                    rapira_grpc_metadata_type_error(key.as_ptr().cast(), key.len());
                    return false;
                }
                if !binary && !crate::call::printable(zend::zstr_bytes((*item).value.str_)) {
                    rapira_grpc_metadata_value_error(key.as_ptr().cast(), key.len());
                    return false;
                }
            }
        }
        true
    }
}

/// # Safety
/// `obj` is under construction. `entries` is a live array zval, ZPP-owned while the constructor runs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_ctor_grpc_metadata(
    obj: *mut zend_object,
    entries: *mut zval,
) -> bool {
    guard(false, || unsafe {
        if !metadata_valid((*entries).value.arr) {
            return false;
        }
        zend::prop_zval((*obj).ce, obj, c"entries", entries);
        !zend::exception_pending()
    })
}
