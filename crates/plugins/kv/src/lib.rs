//! The KV client plugin of Rapira: process-wide storage registry and PHP/C FFI bridge.

pub mod config;

use std::collections::HashMap;
use std::ffi::{CString, c_char};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use rapira_kv_driver::{KvDriver, KvError, KvStep, StorageLimits};
use rapira_sapi::callbacks::guard;
use rapira_sapi::future::{FutureError, FutureOutput, return_rejected, return_resolved, spawn};
use rapira_sapi::zend::{
    Key, entries, ptr_or_empty, throw_error, throw_value_error, zstr_bytes, zval_type,
};
use rapira_sapi::{
    HashTable, IS_NULL, IS_STRING, add_assoc_zval_ex, rapira_array_init, rapira_zval_stringl,
    runtime_context, zend_argument_type_error, zend_class_entry, zend_zval_value_name, zval,
};
use tokio::runtime::Handle;
use tokio::sync::watch;

unsafe extern "C" {
    pub fn rapira_kv_register_classes();
    pub fn rapira_kv_rshutdown();
    pub fn rapira_kv_forget();
    static mut rapira_kv_ce_storage_exception: *mut zend_class_entry;
}

struct StorageEntry {
    name: String,
    driver: Arc<dyn KvDriver>,
    limits: StorageLimits,
}

/// Process-wide KV storage table installed before PHP workers start.
pub struct KvHost {
    storages: Vec<StorageEntry>,
    by_name: HashMap<String, u32>,
}

static HOST: OnceLock<Arc<KvHost>> = OnceLock::new();

impl KvHost {
    /// Starts every configured storage on `io` and installs the process-wide host handle.
    pub fn start(
        settings: config::Settings,
        io: &Handle,
        stop: watch::Receiver<bool>,
    ) -> anyhow::Result<Arc<Self>> {
        let mut storages = Vec::with_capacity(settings.storages.len());
        let mut by_name = HashMap::with_capacity(settings.storages.len());
        for entry in settings.storages {
            let idx = u32::try_from(storages.len()).context("too many KV storages")?;
            let driver = entry
                .storage
                .start(io, stop.clone())
                .with_context(|| format!("starting KV storage \"{}\"", entry.name))?;
            let limits = driver.limits();
            by_name.insert(entry.name.clone(), idx);
            storages.push(StorageEntry {
                name: entry.name,
                driver,
                limits,
            });
        }
        let host = Arc::new(Self { storages, by_name });
        let _ = HOST.set(Arc::clone(&host));
        Ok(host)
    }

    /// Gracefully shuts down all configured storage drivers within `timeout`.
    pub async fn shutdown(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        for entry in &self.storages {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match entry.driver.shutdown() {
                KvStep::Ready(Ok(())) => {}
                KvStep::Ready(Err(err)) => {
                    tracing::warn!(target: "kv", storage = %entry.name, "shutdown failed: {err}");
                }
                KvStep::Pending(fut) => match tokio::time::timeout(left, fut).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(target: "kv", storage = %entry.name, "shutdown failed: {err}");
                    }
                    Err(_) => {
                        tracing::warn!(target: "kv", storage = %entry.name, "shutdown timed out");
                    }
                },
            }
        }
    }

    fn storage(&self, idx: u32) -> Option<&StorageEntry> {
        self.storages.get(idx as usize)
    }
}

struct KvOptionBytes(Option<Bytes>);

impl FutureOutput for KvOptionBytes {
    unsafe fn write_zval(self, rv: *mut zval) {
        unsafe {
            match self.0 {
                None => (*rv).u1.type_info = IS_NULL,
                Some(bytes) => rapira_zval_stringl(rv, ptr_or_empty(&bytes), bytes.len()),
            }
        }
    }
}

struct KvPairs(Vec<(Bytes, Bytes)>);

impl FutureOutput for KvPairs {
    unsafe fn write_zval(self, rv: *mut zval) {
        unsafe {
            rapira_array_init(rv, u32::try_from(self.0.len()).unwrap_or(u32::MAX));
            for (key, value) in self.0 {
                let mut val: zval = std::mem::zeroed();
                rapira_zval_stringl(&mut val, ptr_or_empty(&value), value.len());
                add_assoc_zval_ex(rv, ptr_or_empty(&key), key.len(), &mut val);
            }
        }
    }
}

fn kv_future_error(err: KvError) -> FutureError {
    FutureError {
        target: "kv",
        // SAFETY: `rapira_kv_ce_storage_exception` is written once during MINIT and immutable afterwards.
        ce: unsafe { rapira_kv_ce_storage_exception },
        message: err.to_string(),
    }
}

/// Throws `\ValueError` with `msg` and returns false.
unsafe fn fail_value_error(msg: &str) -> bool {
    let cmsg = CString::new(msg.replace('\0', "\u{FFFD}")).expect("sanitized NUL");
    unsafe { throw_value_error(&cmsg) };
    false
}

fn check_key_len(len: usize, limits: StorageLimits) -> Result<(), String> {
    if len == 0 {
        return Err("key must not be empty".to_owned());
    }
    if len > limits.max_key_len {
        return Err(format!(
            "key length {len} exceeds storage limit of {} bytes",
            limits.max_key_len
        ));
    }
    Ok(())
}

fn check_value_len(len: usize, limits: StorageLimits) -> Result<(), String> {
    if len > limits.max_value_len {
        return Err(format!(
            "value length {len} exceeds storage limit of {} bytes",
            limits.max_value_len
        ));
    }
    Ok(())
}

fn ttl_from_us(ttl_us: i64) -> Option<Duration> {
    (ttl_us > 0).then(|| Duration::from_micros(ttl_us as u64))
}

unsafe fn dispatch_step<T: FutureOutput>(step: KvStep<T>, rv: *mut zval) -> bool {
    match step {
        KvStep::Ready(Ok(val)) => {
            unsafe { return_resolved(val, rv) };
            true
        }
        KvStep::Ready(Err(err)) => {
            unsafe { return_rejected(kv_future_error(err), rv) };
            true
        }
        KvStep::Pending(fut) => {
            let Some(ctx) = runtime_context() else {
                unsafe { throw_error(c"KV plugin runtime is not initialized") };
                return false;
            };
            unsafe {
                spawn(ctx, async move { fut.await.map_err(kv_future_error) }, rv);
            }
            true
        }
    }
}

fn get_storage(idx: u32) -> Option<&'static StorageEntry> {
    HOST.get()?.storage(idx)
}

/// # Safety
/// `out_count` must be a valid writable pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_storage_count(out_count: *mut u32) -> bool {
    guard(false, || {
        let Some(host) = HOST.get() else {
            return false;
        };
        unsafe { *out_count = host.storages.len() as u32 };
        true
    })
}

/// # Safety
/// `name` must be valid for `len` bytes and `out_idx` must be a valid writable pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_find_storage(
    name: *const c_char,
    len: usize,
    out_idx: *mut u32,
) -> bool {
    guard(false, || {
        let Some(host) = HOST.get() else {
            return false;
        };
        let bytes = unsafe { std::slice::from_raw_parts(name.cast::<u8>(), len) };
        let Ok(name) = std::str::from_utf8(bytes) else {
            return false;
        };
        let Some(&idx) = host.by_name.get(name) else {
            return false;
        };
        unsafe { *out_idx = idx };
        true
    })
}

/// # Safety
/// `out_ptr` and `out_len` must be valid writable pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_storage_name(
    idx: u32,
    out_ptr: *mut *const c_char,
    out_len: *mut usize,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        unsafe {
            *out_ptr = ptr_or_empty(entry.name.as_bytes());
            *out_len = entry.name.len();
        }
        true
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_get(
    idx: u32,
    key: *const c_char,
    key_len: usize,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        if let Err(msg) = check_key_len(key_len, entry.limits) {
            return unsafe { fail_value_error(&msg) };
        }
        let bytes = Bytes::copy_from_slice(unsafe {
            std::slice::from_raw_parts(key.cast::<u8>(), key_len)
        });
        let step = match entry.driver.get(bytes) {
            KvStep::Ready(res) => KvStep::Ready(res.map(KvOptionBytes)),
            KvStep::Pending(fut) => {
                KvStep::Pending(Box::pin(async move { fut.await.map(KvOptionBytes) }))
            }
        };
        unsafe { dispatch_step(step, rv) }
    })
}

enum ArgError {
    Value(String),
    Type {
        expected: &'static std::ffi::CStr,
        got: *const c_char,
    },
}

/// Throws `\ValueError` or `\TypeError` after dropping any temporary Rust collections.
unsafe fn throw_arg_error(err: ArgError) -> bool {
    match err {
        ArgError::Value(msg) => unsafe { fail_value_error(&msg) },
        ArgError::Type { expected, got } => {
            unsafe { zend_argument_type_error(1, expected.as_ptr(), got) };
            false
        }
    }
}

unsafe fn read_key_list(ht: *mut HashTable, limits: StorageLimits) -> Result<Vec<Bytes>, ArgError> {
    let mut keys = Vec::new();
    for item in unsafe { entries(ht) } {
        if unsafe { zval_type(item.val) } != IS_STRING {
            return Err(ArgError::Type {
                expected: c"must be a list of strings, %s given",
                got: unsafe { zend_zval_value_name(item.val) },
            });
        }
        let slice = unsafe { zstr_bytes((*item.val).value.str_) };
        check_key_len(slice.len(), limits).map_err(ArgError::Value)?;
        keys.push(Bytes::copy_from_slice(slice));
    }
    Ok(keys)
}

unsafe fn read_kv_map(
    ht: *mut HashTable,
    limits: StorageLimits,
) -> Result<Vec<(Bytes, Bytes)>, ArgError> {
    let mut pairs = Vec::new();
    for item in unsafe { entries(ht) } {
        let key_bytes = match item.key {
            Key::Str(s) => {
                let slice = unsafe { zstr_bytes(s) };
                check_key_len(slice.len(), limits).map_err(ArgError::Value)?;
                Bytes::copy_from_slice(slice)
            }
            Key::Index(h) => {
                let s = (h as i64).to_string();
                check_key_len(s.len(), limits).map_err(ArgError::Value)?;
                Bytes::from(s)
            }
        };
        if unsafe { zval_type(item.val) } != IS_STRING {
            return Err(ArgError::Type {
                expected: c"must be an array of string values, %s given",
                got: unsafe { zend_zval_value_name(item.val) },
            });
        }
        let val_slice = unsafe { zstr_bytes((*item.val).value.str_) };
        check_value_len(val_slice.len(), limits).map_err(ArgError::Value)?;
        let val_bytes = if val_slice.is_empty() {
            Bytes::new()
        } else {
            Bytes::copy_from_slice(val_slice)
        };
        pairs.push((key_bytes, val_bytes));
    }
    Ok(pairs)
}

/// # Safety
/// Called on an active PHP thread; `keys_ht` is a live `HashTable` and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_get_many(
    idx: u32,
    keys_ht: *mut HashTable,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        let keys = match unsafe { read_key_list(keys_ht, entry.limits) } {
            Ok(keys) => keys,
            Err(err) => return unsafe { throw_arg_error(err) },
        };
        if keys.is_empty() {
            unsafe { return_resolved(KvPairs(Vec::new()), rv) };
            return true;
        }
        let step = match entry.driver.get_many(keys) {
            KvStep::Ready(res) => KvStep::Ready(res.map(KvPairs)),
            KvStep::Pending(fut) => {
                KvStep::Pending(Box::pin(async move { fut.await.map(KvPairs) }))
            }
        };
        unsafe { dispatch_step(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_has(
    idx: u32,
    key: *const c_char,
    key_len: usize,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        if let Err(msg) = check_key_len(key_len, entry.limits) {
            return unsafe { fail_value_error(&msg) };
        }
        let bytes = Bytes::copy_from_slice(unsafe {
            std::slice::from_raw_parts(key.cast::<u8>(), key_len)
        });
        let step = entry.driver.has(bytes);
        unsafe { dispatch_step(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` and `val` are valid for their lengths and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_set(
    idx: u32,
    key: *const c_char,
    key_len: usize,
    val: *const c_char,
    val_len: usize,
    ttl_us: i64,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        if let Err(msg) = check_key_len(key_len, entry.limits) {
            return unsafe { fail_value_error(&msg) };
        }
        if let Err(msg) = check_value_len(val_len, entry.limits) {
            return unsafe { fail_value_error(&msg) };
        }
        let key_bytes = Bytes::copy_from_slice(unsafe {
            std::slice::from_raw_parts(key.cast::<u8>(), key_len)
        });
        let val_bytes = if val_len == 0 {
            Bytes::new()
        } else {
            Bytes::copy_from_slice(unsafe { std::slice::from_raw_parts(val.cast::<u8>(), val_len) })
        };
        let step = entry.driver.set(key_bytes, val_bytes, ttl_from_us(ttl_us));
        unsafe { dispatch_step(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `values_ht` is a live `HashTable` and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_set_many(
    idx: u32,
    values_ht: *mut HashTable,
    ttl_us: i64,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        let pairs = match unsafe { read_kv_map(values_ht, entry.limits) } {
            Ok(pairs) => pairs,
            Err(err) => return unsafe { throw_arg_error(err) },
        };
        if pairs.is_empty() {
            unsafe { return_resolved((), rv) };
            return true;
        }
        let step = entry.driver.set_many(pairs, ttl_from_us(ttl_us));
        unsafe { dispatch_step(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_delete(
    idx: u32,
    key: *const c_char,
    key_len: usize,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        if let Err(msg) = check_key_len(key_len, entry.limits) {
            return unsafe { fail_value_error(&msg) };
        }
        let bytes = Bytes::copy_from_slice(unsafe {
            std::slice::from_raw_parts(key.cast::<u8>(), key_len)
        });
        let step = entry.driver.delete(bytes);
        unsafe { dispatch_step(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `keys_ht` is a live `HashTable` and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_delete_many(
    idx: u32,
    keys_ht: *mut HashTable,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        let keys = match unsafe { read_key_list(keys_ht, entry.limits) } {
            Ok(keys) => keys,
            Err(err) => return unsafe { throw_arg_error(err) },
        };
        if keys.is_empty() {
            unsafe { return_resolved((), rv) };
            return true;
        }
        let step = entry.driver.delete_many(keys);
        unsafe { dispatch_step(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_set_ttl(
    idx: u32,
    key: *const c_char,
    key_len: usize,
    ttl_us: i64,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        if let Err(msg) = check_key_len(key_len, entry.limits) {
            return unsafe { fail_value_error(&msg) };
        }
        let bytes = Bytes::copy_from_slice(unsafe {
            std::slice::from_raw_parts(key.cast::<u8>(), key_len)
        });
        let step = entry.driver.set_ttl(bytes, ttl_from_us(ttl_us));
        unsafe { dispatch_step(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_clear(idx: u32, rv: *mut zval) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        let step = entry.driver.clear();
        unsafe { dispatch_step(step, rv) }
    })
}
