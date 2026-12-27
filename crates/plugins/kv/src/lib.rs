//! The KV client plugin of Rapira: process-wide storage registry and PHP/C FFI bridge.

pub mod config;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, c_char};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use rapira_kv_driver::{KvBytes, KvDriver, KvEntry, KvError, KvKey, KvStep, StorageLimits};
use rapira_sapi::callbacks::guard;
use rapira_sapi::future::{FutureError, FutureOutput, FuturePtr, attach_rejected, attach_spawned};
use rapira_sapi::zend::{Key, entries, ptr_or_empty, throw_error, zstr_bytes, zval_type};
use rapira_sapi::{
    HashTable, IS_FALSE, IS_NULL, IS_STRING, IS_TRUE, add_assoc_zval_ex, add_next_index_stringl,
    rapira_array_init, rapira_zval_stringl, runtime_context, zend_argument_type_error,
    zend_class_entry, zend_value_error, zend_zval_value_name, zval,
};
use tokio::runtime::Handle;
use tokio::sync::watch;

unsafe extern "C" {
    pub fn rapira_kv_register_classes();
    pub fn rapira_kv_rshutdown();
    pub fn rapira_kv_forget();
    static mut rapira_kv_ce_storage_exception: *mut zend_class_entry;
}

const KV_STEP_ERR: u8 = 0;
const KV_STEP_PENDING: u8 = 1;
const KV_STEP_RESOLVED: u8 = 2;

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

static HOST: OnceLock<KvHost> = OnceLock::new();

impl KvHost {
    /// Starts every configured storage on `io` and installs the process-wide host handle.
    pub fn start(
        settings: config::Settings,
        io: &Handle,
        stop: watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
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
        HOST.set(Self { storages, by_name })
            .map_err(|_| anyhow!("KV host is already started"))?;
        Ok(())
    }

    fn storage(&self, idx: u32) -> Option<&StorageEntry> {
        self.storages.get(idx as usize)
    }
}

fn assoc_key_ptr(key: &[u8]) -> *const c_char {
    // php-src `_zend_handle_numeric_str` reads `key[1]` when `key[0] == '-'` without checking `length`.
    if key == b"-" {
        c"-".as_ptr()
    } else {
        ptr_or_empty(key)
    }
}

struct KvOptionBytes(Option<KvBytes>);

impl FutureOutput for KvOptionBytes {
    unsafe fn write_zval(&self, rv: *mut zval) {
        unsafe {
            match &self.0 {
                None => (*rv).u1.type_info = IS_NULL,
                Some(bytes) => rapira_zval_stringl(rv, ptr_or_empty(bytes.as_slice()), bytes.len()),
            }
        }
    }
}

struct KvPairs(Vec<KvEntry>);

impl FutureOutput for KvPairs {
    unsafe fn write_zval(&self, rv: *mut zval) {
        unsafe {
            rapira_array_init(rv, u32::try_from(self.0.len()).unwrap_or(u32::MAX));
            for entry in &self.0 {
                let mut val: zval = std::mem::zeroed();
                rapira_zval_stringl(
                    &mut val,
                    ptr_or_empty(entry.value.as_slice()),
                    entry.value.len(),
                );
                add_assoc_zval_ex(
                    rv,
                    assoc_key_ptr(entry.key.as_slice()),
                    entry.key.len(),
                    &mut val,
                );
            }
        }
    }
}

/// Heap-backed inline results parked off the call stack across Zend allocations so a PHP OOM
/// `zend_bailout()` reclaims them through `rapira_kv_forget()`.
enum ReadyScratch {
    Bytes(KvBytes),
    Pairs(KvPairs),
}

thread_local! {
    static READY_SCRATCH: RefCell<Option<ReadyScratch>> = const { RefCell::new(None) };
}

fn clear_ready_scratch() {
    READY_SCRATCH.with(|s| {
        s.borrow_mut().take();
    });
}

/// # Safety
/// Called on the active PHP worker thread during RSHUTDOWN or request teardown after bailout.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_clear_scratch() {
    guard((), clear_ready_scratch);
}

fn kv_future_error(err: KvError) -> FutureError {
    FutureError {
        target: "kv",
        // SAFETY: `rapira_kv_ce_storage_exception` is written once during MINIT and immutable afterwards.
        ce: unsafe { rapira_kv_ce_storage_exception },
        message: err.into_message(),
    }
}

fn duration_from_us(us: i64) -> Option<Duration> {
    (us > 0).then(|| Duration::from_micros(us as u64))
}

type PendingFuture<T> = Pin<Box<dyn Future<Output = Result<T, KvError>> + Send + 'static>>;

struct MappedKvFuture<Raw, Out> {
    fut: PendingFuture<Raw>,
    wrap: fn(Raw) -> Out,
}

impl<Raw, Out> Future for MappedKvFuture<Raw, Out> {
    type Output = Result<Out, FutureError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.fut.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(raw)) => Poll::Ready(Ok((self.wrap)(raw))),
            Poll::Ready(Err(err)) => Poll::Ready(Err(kv_future_error(err))),
        }
    }
}

unsafe fn write_ready_unit(_: (), memo: *mut zval) {
    unsafe { (*memo).u1.type_info = IS_NULL };
}

unsafe fn write_ready_bool(val: bool, memo: *mut zval) {
    unsafe { (*memo).u1.type_info = if val { IS_TRUE } else { IS_FALSE } };
}

unsafe fn write_ready_option_bytes(val: Option<KvBytes>, memo: *mut zval) {
    match val {
        None => unsafe { (*memo).u1.type_info = IS_NULL },
        Some(bytes) if bytes.is_inline() => {
            // Inline KvBytes owns no heap allocation, so a PHP OOM bailout cannot leak it.
            unsafe { rapira_zval_stringl(memo, ptr_or_empty(bytes.as_slice()), bytes.len()) };
        }
        Some(bytes) => {
            READY_SCRATCH.with(|s| *s.borrow_mut() = Some(ReadyScratch::Bytes(bytes)));
            // SAFETY: only this thread reads READY_SCRATCH, no RefCell borrow spans the Zend call,
            // and bailout clears READY_SCRATCH through `rapira_kv_forget()`.
            let slice = match unsafe { &*READY_SCRATCH.with(RefCell::as_ptr) } {
                Some(ReadyScratch::Bytes(b)) => b.as_slice(),
                _ => unreachable!(),
            };
            unsafe { rapira_zval_stringl(memo, ptr_or_empty(slice), slice.len()) };
            clear_ready_scratch();
        }
    }
}

unsafe fn write_ready_pairs(pairs: Vec<KvEntry>, memo: *mut zval) {
    READY_SCRATCH.with(|s| *s.borrow_mut() = Some(ReadyScratch::Pairs(KvPairs(pairs))));
    // SAFETY: only this thread reads READY_SCRATCH, no RefCell borrow spans the Zend call,
    // and bailout clears READY_SCRATCH through `rapira_kv_forget()`.
    let val = match unsafe { &*READY_SCRATCH.with(RefCell::as_ptr) } {
        Some(ReadyScratch::Pairs(v)) => v,
        _ => unreachable!(),
    };
    unsafe { val.write_zval(memo) };
    clear_ready_scratch();
}

unsafe fn finish_step<Raw, Out>(
    step: KvStep<Raw>,
    handle: *mut FuturePtr,
    memo: *mut zval,
    wrap: fn(Raw) -> Out,
    write_ready: unsafe fn(Raw, *mut zval),
) -> u8
where
    Raw: Send + 'static,
    Out: FutureOutput,
{
    match step {
        KvStep::Ready(Ok(raw)) => {
            unsafe { write_ready(raw, memo) };
            KV_STEP_RESOLVED
        }
        KvStep::Ready(Err(err)) => {
            unsafe { attach_rejected(handle, kv_future_error(err)) };
            KV_STEP_PENDING
        }
        KvStep::Pending(fut) => {
            let Some(ctx) = runtime_context() else {
                drop(fut);
                unsafe { throw_error(c"KV plugin runtime is not initialized") };
                return KV_STEP_ERR;
            };
            unsafe { attach_spawned(handle, ctx, MappedKvFuture { fut, wrap }) };
            KV_STEP_PENDING
        }
    }
}

fn get_storage(idx: u32) -> Option<&'static StorageEntry> {
    HOST.get()?.storage(idx)
}

#[derive(Clone, Copy)]
enum ArgError {
    EmptyKey,
    KeyTooLong {
        len: usize,
        max: usize,
    },
    ValueTooLong {
        len: usize,
        max: usize,
    },
    Type {
        expected: &'static CStr,
        got: *const c_char,
    },
}

fn check_key_len(len: usize, limits: StorageLimits) -> Result<(), ArgError> {
    if len == 0 {
        return Err(ArgError::EmptyKey);
    }
    if len > limits.max_key_len {
        return Err(ArgError::KeyTooLong {
            len,
            max: limits.max_key_len,
        });
    }
    Ok(())
}

fn check_value_len(len: usize, limits: StorageLimits) -> Result<(), ArgError> {
    if len > limits.max_value_len {
        return Err(ArgError::ValueTooLong {
            len,
            max: limits.max_value_len,
        });
    }
    Ok(())
}

/// Throws `\ValueError` or `\TypeError` directly without heap allocations after callers drop temporary buffers.
unsafe fn throw_arg_error(err: ArgError) {
    unsafe {
        match err {
            ArgError::EmptyKey => {
                zend_value_error(c"key must not be empty".as_ptr());
            }
            ArgError::KeyTooLong { len, max } => {
                zend_value_error(
                    c"key length %zu exceeds storage limit of %zu bytes".as_ptr(),
                    len,
                    max,
                );
            }
            ArgError::ValueTooLong { len, max } => {
                zend_value_error(
                    c"value length %zu exceeds storage limit of %zu bytes".as_ptr(),
                    len,
                    max,
                );
            }
            ArgError::Type { expected, got } => {
                zend_argument_type_error(1, expected.as_ptr(), got);
            }
        }
    }
}

fn format_i64(n: i64, buf: &mut [u8; 20]) -> &[u8] {
    let neg = n < 0;
    let mut mag = n.unsigned_abs();
    let mut idx = buf.len();
    loop {
        idx -= 1;
        buf[idx] = b'0' + (mag % 10) as u8;
        mag /= 10;
        if mag == 0 {
            break;
        }
    }
    if neg {
        idx -= 1;
        buf[idx] = b'-';
    }
    &buf[idx..]
}

/// Reads key values from `$keys` in iteration order.
/// Ignores PHP array keys intentionally so associative arrays and filtered lists both work.
unsafe fn read_key_list(ht: *mut HashTable, limits: StorageLimits) -> Result<Vec<KvKey>, ArgError> {
    let mut keys = Vec::with_capacity(unsafe { (*ht).nNumOfElements as usize });
    for item in unsafe { entries(ht) } {
        if unsafe { zval_type(item.val) } != IS_STRING {
            return Err(ArgError::Type {
                expected: c"must be a list of strings, %s given",
                got: unsafe { zend_zval_value_name(item.val) },
            });
        }
        let slice = unsafe { zstr_bytes((*item.val).value.str_) };
        check_key_len(slice.len(), limits)?;
        keys.push(KvKey::copy_from_slice(slice));
    }
    Ok(keys)
}

/// Borrows live `zend_string` byte slices from `$keys` in iteration order.
/// Ignores PHP array keys intentionally so associative arrays and filtered lists both work.
unsafe fn read_key_slices<'a>(
    ht: *mut HashTable,
    limits: StorageLimits,
) -> Result<Vec<&'a [u8]>, ArgError> {
    let mut keys = Vec::with_capacity(unsafe { (*ht).nNumOfElements as usize });
    for item in unsafe { entries(ht) } {
        if unsafe { zval_type(item.val) } != IS_STRING {
            return Err(ArgError::Type {
                expected: c"must be a list of strings, %s given",
                got: unsafe { zend_zval_value_name(item.val) },
            });
        }
        let slice = unsafe { zstr_bytes((*item.val).value.str_) };
        check_key_len(slice.len(), limits)?;
        keys.push(slice);
    }
    Ok(keys)
}

unsafe fn read_kv_map(ht: *mut HashTable, limits: StorageLimits) -> Result<Vec<KvEntry>, ArgError> {
    let mut pairs = Vec::with_capacity(unsafe { (*ht).nNumOfElements as usize });
    let mut num_buf = [0u8; 20];
    for item in unsafe { entries(ht) } {
        let key = match item.key {
            Key::Str(s) => {
                let slice = unsafe { zstr_bytes(s) };
                check_key_len(slice.len(), limits)?;
                KvKey::copy_from_slice(slice)
            }
            Key::Index(h) => {
                let bytes = format_i64(h as i64, &mut num_buf);
                check_key_len(bytes.len(), limits)?;
                KvKey::copy_from_slice(bytes)
            }
        };
        if unsafe { zval_type(item.val) } != IS_STRING {
            return Err(ArgError::Type {
                expected: c"must be an array of string values, %s given",
                got: unsafe { zend_zval_value_name(item.val) },
            });
        }
        let val_slice = unsafe { zstr_bytes((*item.val).value.str_) };
        check_value_len(val_slice.len(), limits)?;
        let value = KvBytes::copy_from_slice(val_slice);
        pairs.push(KvEntry { key, value });
    }
    Ok(pairs)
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
/// `name` must be valid for `len` bytes and the output pointers must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_find_storage(
    name: *const c_char,
    len: usize,
    out_idx: *mut u32,
    out_max_key_len: *mut usize,
    out_max_value_len: *mut usize,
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
        let limits = host.storages[idx as usize].limits;
        unsafe {
            *out_idx = idx;
            *out_max_key_len = limits.max_key_len;
            *out_max_value_len = limits.max_value_len;
        }
        true
    })
}

/// # Safety
/// Called on an active PHP thread and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_storage_names(rv: *mut zval) -> bool {
    guard(false, || {
        let Some(host) = HOST.get() else {
            return false;
        };
        unsafe {
            rapira_array_init(rv, host.storages.len() as u32);
            for entry in &host.storages {
                add_next_index_stringl(rv, ptr_or_empty(entry.name.as_bytes()), entry.name.len());
            }
        }
        true
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `handle`/`memo` belong to a live `Future`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_get(
    idx: u32,
    timeout_us: i64,
    key: *const c_char,
    key_len: usize,
    handle: *mut FuturePtr,
    memo: *mut zval,
) -> u8 {
    guard(KV_STEP_ERR, || {
        let Some(entry) = get_storage(idx) else {
            return KV_STEP_ERR;
        };
        let key_slice = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_len) };
        let step = entry.driver.get(duration_from_us(timeout_us), key_slice);
        unsafe { finish_step(step, handle, memo, KvOptionBytes, write_ready_option_bytes) }
    })
}

/// # Safety
/// Called on an active PHP thread; `keys_ht` is a live `HashTable` and `handle`/`memo` belong to a live `Future`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_get_many(
    idx: u32,
    timeout_us: i64,
    keys_ht: *mut HashTable,
    handle: *mut FuturePtr,
    memo: *mut zval,
) -> u8 {
    guard(KV_STEP_ERR, || {
        let Some(entry) = get_storage(idx) else {
            return KV_STEP_ERR;
        };
        let keys = match unsafe { read_key_list(keys_ht, entry.limits) } {
            Ok(keys) => keys,
            Err(err) => {
                unsafe { throw_arg_error(err) };
                return KV_STEP_ERR;
            }
        };
        let step = entry.driver.get_many(duration_from_us(timeout_us), keys);
        unsafe { finish_step(step, handle, memo, KvPairs, write_ready_pairs) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `handle`/`memo` belong to a live `Future`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_has(
    idx: u32,
    timeout_us: i64,
    key: *const c_char,
    key_len: usize,
    handle: *mut FuturePtr,
    memo: *mut zval,
) -> u8 {
    guard(KV_STEP_ERR, || {
        let Some(entry) = get_storage(idx) else {
            return KV_STEP_ERR;
        };
        let key_slice = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_len) };
        let step = entry.driver.has(duration_from_us(timeout_us), key_slice);
        unsafe { finish_step(step, handle, memo, |v| v, write_ready_bool) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` and `val` are valid for their lengths and `handle`/`memo` belong to a live `Future`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_set(
    idx: u32,
    timeout_us: i64,
    key: *const c_char,
    key_len: usize,
    val: *const c_char,
    val_len: usize,
    ttl_us: i64,
    handle: *mut FuturePtr,
    memo: *mut zval,
) -> u8 {
    guard(KV_STEP_ERR, || {
        let Some(entry) = get_storage(idx) else {
            return KV_STEP_ERR;
        };
        let key_slice = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_len) };
        let val_slice = unsafe { std::slice::from_raw_parts(val.cast::<u8>(), val_len) };
        let step = entry.driver.set(
            duration_from_us(timeout_us),
            key_slice,
            val_slice,
            duration_from_us(ttl_us),
        );
        unsafe { finish_step(step, handle, memo, |()| (), write_ready_unit) }
    })
}

/// # Safety
/// Called on an active PHP thread; `values_ht` is a live `HashTable` and `handle`/`memo` belong to a live `Future`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_set_many(
    idx: u32,
    timeout_us: i64,
    values_ht: *mut HashTable,
    ttl_us: i64,
    handle: *mut FuturePtr,
    memo: *mut zval,
) -> u8 {
    guard(KV_STEP_ERR, || {
        let Some(entry) = get_storage(idx) else {
            return KV_STEP_ERR;
        };
        let pairs = match unsafe { read_kv_map(values_ht, entry.limits) } {
            Ok(pairs) => pairs,
            Err(err) => {
                unsafe { throw_arg_error(err) };
                return KV_STEP_ERR;
            }
        };
        let step = entry.driver.set_many(
            duration_from_us(timeout_us),
            pairs,
            duration_from_us(ttl_us),
        );
        unsafe { finish_step(step, handle, memo, |()| (), write_ready_unit) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `handle`/`memo` belong to a live `Future`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_delete(
    idx: u32,
    timeout_us: i64,
    key: *const c_char,
    key_len: usize,
    handle: *mut FuturePtr,
    memo: *mut zval,
) -> u8 {
    guard(KV_STEP_ERR, || {
        let Some(entry) = get_storage(idx) else {
            return KV_STEP_ERR;
        };
        let key_slice = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_len) };
        let step = entry.driver.delete(duration_from_us(timeout_us), key_slice);
        unsafe { finish_step(step, handle, memo, |()| (), write_ready_unit) }
    })
}

/// # Safety
/// Called on an active PHP thread; `keys_ht` is a live `HashTable` and `handle`/`memo` belong to a live `Future`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_delete_many(
    idx: u32,
    timeout_us: i64,
    keys_ht: *mut HashTable,
    handle: *mut FuturePtr,
    memo: *mut zval,
) -> u8 {
    guard(KV_STEP_ERR, || {
        let Some(entry) = get_storage(idx) else {
            return KV_STEP_ERR;
        };
        let keys = match unsafe { read_key_slices(keys_ht, entry.limits) } {
            Ok(keys) => keys,
            Err(err) => {
                unsafe { throw_arg_error(err) };
                return KV_STEP_ERR;
            }
        };
        let step = entry
            .driver
            .delete_many(duration_from_us(timeout_us), &keys);
        drop(keys);
        unsafe { finish_step(step, handle, memo, |()| (), write_ready_unit) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `handle`/`memo` belong to a live `Future`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_set_ttl(
    idx: u32,
    timeout_us: i64,
    key: *const c_char,
    key_len: usize,
    ttl_us: i64,
    handle: *mut FuturePtr,
    memo: *mut zval,
) -> u8 {
    guard(KV_STEP_ERR, || {
        let Some(entry) = get_storage(idx) else {
            return KV_STEP_ERR;
        };
        let key_slice = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_len) };
        let step = entry.driver.set_ttl(
            duration_from_us(timeout_us),
            key_slice,
            duration_from_us(ttl_us),
        );
        unsafe { finish_step(step, handle, memo, |v| v, write_ready_bool) }
    })
}

/// # Safety
/// Called on an active PHP thread and `handle`/`memo` belong to a live `Future`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_clear(
    idx: u32,
    timeout_us: i64,
    handle: *mut FuturePtr,
    memo: *mut zval,
) -> u8 {
    guard(KV_STEP_ERR, || {
        let Some(entry) = get_storage(idx) else {
            return KV_STEP_ERR;
        };
        let step = entry.driver.clear(duration_from_us(timeout_us));
        unsafe { finish_step(step, handle, memo, |()| (), write_ready_unit) }
    })
}

#[cfg(test)]
mod tests {
    use super::format_i64;

    #[test]
    fn format_i64_handles_boundaries() {
        let cases = [
            (0i64, "0"),
            (42, "42"),
            (-1, "-1"),
            (i64::MAX, "9223372036854775807"),
            (i64::MIN, "-9223372036854775808"),
        ];
        let mut buf = [0u8; 20];
        for (val, want) in cases {
            assert_eq!(format_i64(val, &mut buf), want.as_bytes());
        }
    }
}
