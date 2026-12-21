//! The KV client plugin of Rapira: process-wide storage registry and PHP/C FFI bridge.

pub mod config;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, anyhow};
use rapira_kv_driver::{KvBytes, KvDriver, KvEntry, KvError, KvKey, KvStep, StorageLimits};
use rapira_sapi::callbacks::guard;
use rapira_sapi::future::{
    FutureError, FutureOutput, alloc_pending, attach_rejected, attach_spawned, return_resolved,
};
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

static HOST: OnceLock<KvHost> = OnceLock::new();

impl KvHost {
    /// Starts every configured storage on `io` and installs the process-wide host handle.
    pub fn start(
        settings: config::Settings,
        io: &Handle,
        stop: watch::Receiver<bool>,
    ) -> anyhow::Result<&'static Self> {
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
        Ok(HOST.get().expect("HOST was just initialized"))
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

type PendingFuture<T> = Pin<Box<dyn Future<Output = Result<T, KvError>> + Send + 'static>>;

/// Owned Rust payloads parked off the call stack across Zend allocations so a PHP OOM
/// `zend_bailout()` reclaims them through `rapira_kv_forget()`.
enum Scratch {
    OptionBytes(KvOptionBytes),
    Pairs(KvPairs),
    Error(FutureError),
    Message(CString),
    PendingOptionBytes(PendingFuture<Option<KvBytes>>),
    PendingPairs(PendingFuture<Vec<KvEntry>>),
    PendingBool(PendingFuture<bool>),
    PendingUnit(PendingFuture<()>),
}

thread_local! {
    static SCRATCH: RefCell<Option<Scratch>> = const { RefCell::new(None) };
}

fn stash_scratch(val: Scratch) {
    SCRATCH.with(|s| *s.borrow_mut() = Some(val));
}

fn take_scratch() -> Option<Scratch> {
    SCRATCH.with(|s| s.borrow_mut().take())
}

/// # Safety
/// Called on the active PHP worker thread during RSHUTDOWN or request teardown after bailout.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_clear_scratch() {
    guard((), || {
        take_scratch();
    });
}

fn kv_future_error(err: KvError) -> FutureError {
    FutureError {
        target: "kv",
        // SAFETY: `rapira_kv_ce_storage_exception` is written once during MINIT and immutable afterwards.
        ce: unsafe { rapira_kv_ce_storage_exception },
        message: err.to_string(),
    }
}

/// Throws `\ValueError` with `msg` and returns false, keeping no owned Rust value across Zend.
unsafe fn fail_value_error(msg: String) -> bool {
    let cmsg = CString::new(msg.replace('\0', "\u{FFFD}")).expect("sanitized NUL");
    drop(msg);
    stash_scratch(Scratch::Message(cmsg));
    // SAFETY: only this thread reads SCRATCH, no RefCell borrow spans the Zend call, and bailout clears SCRATCH.
    let cstr: &CStr = match unsafe { &*SCRATCH.with(RefCell::as_ptr) } {
        Some(Scratch::Message(c)) => c.as_c_str(),
        _ => unreachable!(),
    };
    unsafe { throw_value_error(cstr) };
    take_scratch();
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

fn duration_from_us(us: i64) -> Option<Duration> {
    (us > 0).then(|| Duration::from_micros(us as u64))
}

trait KvDispatch: FutureOutput + Sized {
    type Raw: Send + 'static;

    fn wrap(raw: Self::Raw) -> Self;
    unsafe fn return_ready(self, rv: *mut zval);
    fn stash_pending(fut: PendingFuture<Self::Raw>);
    fn take_pending(scratch: Scratch) -> PendingFuture<Self::Raw>;
}

impl KvDispatch for () {
    type Raw = ();

    fn wrap(_: ()) {}

    unsafe fn return_ready(self, rv: *mut zval) {
        unsafe { return_resolved(&self, rv) };
    }

    fn stash_pending(fut: PendingFuture<()>) {
        stash_scratch(Scratch::PendingUnit(fut));
    }

    fn take_pending(scratch: Scratch) -> PendingFuture<()> {
        match scratch {
            Scratch::PendingUnit(fut) => fut,
            _ => unreachable!(),
        }
    }
}

impl KvDispatch for bool {
    type Raw = bool;

    fn wrap(raw: bool) -> bool {
        raw
    }

    unsafe fn return_ready(self, rv: *mut zval) {
        unsafe { return_resolved(&self, rv) };
    }

    fn stash_pending(fut: PendingFuture<bool>) {
        stash_scratch(Scratch::PendingBool(fut));
    }

    fn take_pending(scratch: Scratch) -> PendingFuture<bool> {
        match scratch {
            Scratch::PendingBool(fut) => fut,
            _ => unreachable!(),
        }
    }
}

impl KvDispatch for KvOptionBytes {
    type Raw = Option<KvBytes>;

    fn wrap(raw: Option<KvBytes>) -> Self {
        Self(raw)
    }

    unsafe fn return_ready(self, rv: *mut zval) {
        if self.0.as_ref().is_none_or(KvBytes::is_inline) {
            // None and inline KvBytes own no heap allocation, so a PHP OOM bailout cannot leak them.
            unsafe { return_resolved(&self, rv) };
            return;
        }
        stash_scratch(Scratch::OptionBytes(self));
        // SAFETY: only this thread reads SCRATCH, no RefCell borrow spans the Zend call, and bailout clears SCRATCH.
        let val = match unsafe { &*SCRATCH.with(RefCell::as_ptr) } {
            Some(Scratch::OptionBytes(v)) => v,
            _ => unreachable!(),
        };
        unsafe { return_resolved(val, rv) };
        take_scratch();
    }

    fn stash_pending(fut: PendingFuture<Option<KvBytes>>) {
        stash_scratch(Scratch::PendingOptionBytes(fut));
    }

    fn take_pending(scratch: Scratch) -> PendingFuture<Option<KvBytes>> {
        match scratch {
            Scratch::PendingOptionBytes(fut) => fut,
            _ => unreachable!(),
        }
    }
}

impl KvDispatch for KvPairs {
    type Raw = Vec<KvEntry>;

    fn wrap(raw: Vec<KvEntry>) -> Self {
        Self(raw)
    }

    unsafe fn return_ready(self, rv: *mut zval) {
        stash_scratch(Scratch::Pairs(self));
        // SAFETY: only this thread reads SCRATCH, no RefCell borrow spans the Zend call, and bailout clears SCRATCH.
        let val = match unsafe { &*SCRATCH.with(RefCell::as_ptr) } {
            Some(Scratch::Pairs(v)) => v,
            _ => unreachable!(),
        };
        unsafe { return_resolved(val, rv) };
        take_scratch();
    }

    fn stash_pending(fut: PendingFuture<Vec<KvEntry>>) {
        stash_scratch(Scratch::PendingPairs(fut));
    }

    fn take_pending(scratch: Scratch) -> PendingFuture<Vec<KvEntry>> {
        match scratch {
            Scratch::PendingPairs(fut) => fut,
            _ => unreachable!(),
        }
    }
}

unsafe fn dispatch_step<T: KvDispatch>(step: KvStep<T::Raw>, rv: *mut zval) -> bool {
    match step {
        KvStep::Ready(Ok(raw)) => {
            unsafe { T::wrap(raw).return_ready(rv) };
            true
        }
        KvStep::Ready(Err(err)) => {
            stash_scratch(Scratch::Error(kv_future_error(err)));
            let handle = unsafe { alloc_pending(rv) };
            let err = match take_scratch() {
                Some(Scratch::Error(err)) => err,
                _ => unreachable!(),
            };
            unsafe { attach_rejected(handle, err) };
            true
        }
        KvStep::Pending(fut) => {
            let Some(ctx) = runtime_context() else {
                drop(fut);
                unsafe { throw_error(c"KV plugin runtime is not initialized") };
                return false;
            };
            T::stash_pending(fut);
            let handle = unsafe { alloc_pending(rv) };
            let fut = T::take_pending(take_scratch().expect("pending future stashed"));
            unsafe {
                attach_spawned(handle, ctx, async move {
                    fut.await.map(T::wrap).map_err(kv_future_error)
                });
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
    timeout_us: i64,
    key: *const c_char,
    key_len: usize,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        if let Err(msg) = check_key_len(key_len, entry.limits) {
            return unsafe { fail_value_error(msg) };
        }
        let key_slice = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_len) };
        let step = entry.driver.get(duration_from_us(timeout_us), key_slice);
        unsafe { dispatch_step::<KvOptionBytes>(step, rv) }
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
        ArgError::Value(msg) => unsafe { fail_value_error(msg) },
        ArgError::Type { expected, got } => {
            unsafe { zend_argument_type_error(1, expected.as_ptr(), got) };
            false
        }
    }
}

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
        check_key_len(slice.len(), limits).map_err(ArgError::Value)?;
        keys.push(KvKey::copy_from_slice(slice));
    }
    Ok(keys)
}

unsafe fn read_kv_map(ht: *mut HashTable, limits: StorageLimits) -> Result<Vec<KvEntry>, ArgError> {
    let mut pairs = Vec::with_capacity(unsafe { (*ht).nNumOfElements as usize });
    for item in unsafe { entries(ht) } {
        let key = match item.key {
            Key::Str(s) => {
                let slice = unsafe { zstr_bytes(s) };
                check_key_len(slice.len(), limits).map_err(ArgError::Value)?;
                KvKey::copy_from_slice(slice)
            }
            Key::Index(h) => {
                let s = (h as i64).to_string();
                check_key_len(s.len(), limits).map_err(ArgError::Value)?;
                KvKey::copy_from_slice(s.as_bytes())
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
        let value = KvBytes::copy_from_slice(val_slice);
        pairs.push(KvEntry { key, value });
    }
    Ok(pairs)
}

/// # Safety
/// Called on an active PHP thread; `keys_ht` is a live `HashTable` and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_get_many(
    idx: u32,
    timeout_us: i64,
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
            drop(keys);
            unsafe { return_resolved(&KvPairs(Vec::new()), rv) };
            return true;
        }
        let step = entry.driver.get_many(duration_from_us(timeout_us), keys);
        unsafe { dispatch_step::<KvPairs>(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_has(
    idx: u32,
    timeout_us: i64,
    key: *const c_char,
    key_len: usize,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        if let Err(msg) = check_key_len(key_len, entry.limits) {
            return unsafe { fail_value_error(msg) };
        }
        let key_slice = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_len) };
        let step = entry.driver.has(duration_from_us(timeout_us), key_slice);
        unsafe { dispatch_step::<bool>(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` and `val` are valid for their lengths and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_set(
    idx: u32,
    timeout_us: i64,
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
            return unsafe { fail_value_error(msg) };
        }
        if let Err(msg) = check_value_len(val_len, entry.limits) {
            return unsafe { fail_value_error(msg) };
        }
        let key_slice = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_len) };
        let val_slice = unsafe { std::slice::from_raw_parts(val.cast::<u8>(), val_len) };
        let step = entry.driver.set(
            duration_from_us(timeout_us),
            key_slice,
            val_slice,
            duration_from_us(ttl_us),
        );
        unsafe { dispatch_step::<()>(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `values_ht` is a live `HashTable` and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_set_many(
    idx: u32,
    timeout_us: i64,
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
            drop(pairs);
            unsafe { return_resolved(&(), rv) };
            return true;
        }
        let step = entry.driver.set_many(
            duration_from_us(timeout_us),
            pairs,
            duration_from_us(ttl_us),
        );
        unsafe { dispatch_step::<()>(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_delete(
    idx: u32,
    timeout_us: i64,
    key: *const c_char,
    key_len: usize,
    rv: *mut zval,
) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        if let Err(msg) = check_key_len(key_len, entry.limits) {
            return unsafe { fail_value_error(msg) };
        }
        let key_slice = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_len) };
        let step = entry.driver.delete(duration_from_us(timeout_us), key_slice);
        unsafe { dispatch_step::<()>(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `keys_ht` is a live `HashTable` and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_delete_many(
    idx: u32,
    timeout_us: i64,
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
            drop(keys);
            unsafe { return_resolved(&(), rv) };
            return true;
        }
        let step = entry.driver.delete_many(duration_from_us(timeout_us), keys);
        unsafe { dispatch_step::<()>(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread; `key` is valid for `key_len` bytes and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_set_ttl(
    idx: u32,
    timeout_us: i64,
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
            return unsafe { fail_value_error(msg) };
        }
        let key_slice = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_len) };
        let step = entry.driver.set_ttl(
            duration_from_us(timeout_us),
            key_slice,
            duration_from_us(ttl_us),
        );
        unsafe { dispatch_step::<bool>(step, rv) }
    })
}

/// # Safety
/// Called on an active PHP thread and `rv` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_kv_rs_clear(idx: u32, timeout_us: i64, rv: *mut zval) -> bool {
    guard(false, || {
        let Some(entry) = get_storage(idx) else {
            return false;
        };
        let step = entry.driver.clear(duration_from_us(timeout_us));
        unsafe { dispatch_step::<()>(step, rv) }
    })
}
