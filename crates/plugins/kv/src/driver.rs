//! Key-value storage driver contract for Rapira.
//!
//! Driver modules under `drivers/` depend only on this module and do not touch PHP or SAPI. Each operation
//! returns `KvStep<T>` so instant local drivers (`memory`) complete inline without touching Tokio
//! while async network (`redis`) and blocking disk drivers run on the host runtime.

use std::borrow::Borrow;
use std::fmt;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::mem::MaybeUninit;
use std::ops::Deref;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::runtime::Handle;
use tokio::sync::watch;

/// Maximum byte length stored inline in `KvBytes` without heap allocation (fits 36-byte UUIDs in 40 B).
const INLINE_CAP: usize = 38;

/// Owned byte buffer: inline up to 38 bytes without heap allocation or atomic refcounting,
/// falling back to refcounted `Bytes` for larger payloads.
pub struct KvBytes(KvBytesRepr);

/// Owned KV key buffer.
pub type KvKey = KvBytes;

enum KvBytesRepr {
    Inline {
        len: u8,
        buf: [MaybeUninit<u8>; INLINE_CAP],
    },
    Shared(Bytes),
}

const _: () = assert!(size_of::<KvBytes>() == 40);

impl KvBytes {
    /// Copies `src` inline when `src.len() <= 38`, or into a shared `Bytes` buffer.
    #[inline]
    pub fn copy_from_slice(src: &[u8]) -> Self {
        if src.len() <= INLINE_CAP {
            let mut buf = [MaybeUninit::uninit(); INLINE_CAP];
            // SAFETY: `src.len() <= INLINE_CAP`, buffers do not overlap, and `buf` holds `INLINE_CAP` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src.as_ptr(),
                    buf.as_mut_ptr().cast::<u8>(),
                    src.len(),
                );
            }
            Self(KvBytesRepr::Inline {
                len: src.len() as u8,
                buf,
            })
        } else {
            Self(KvBytesRepr::Shared(Bytes::copy_from_slice(src)))
        }
    }

    /// Returns true when the bytes live inline without a heap allocation.
    #[inline]
    pub fn is_inline(&self) -> bool {
        matches!(self.0, KvBytesRepr::Inline { .. })
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match &self.0 {
            KvBytesRepr::Inline { len, buf } => {
                // SAFETY: `copy_from_slice` and `Clone` initialize `buf[..len]` with `len <= INLINE_CAP`.
                unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), usize::from(*len)) }
            }
            KvBytesRepr::Shared(bytes) => bytes.as_ref(),
        }
    }
}

impl Clone for KvBytes {
    #[inline]
    fn clone(&self) -> Self {
        match &self.0 {
            KvBytesRepr::Inline { len, buf } => {
                let n = usize::from(*len);
                let mut out = [MaybeUninit::uninit(); INLINE_CAP];
                // SAFETY: `buf[..n]` is initialized and `n <= INLINE_CAP`.
                unsafe {
                    std::ptr::copy_nonoverlapping(buf.as_ptr(), out.as_mut_ptr(), n);
                }
                Self(KvBytesRepr::Inline {
                    len: *len,
                    buf: out,
                })
            }
            KvBytesRepr::Shared(bytes) => Self(KvBytesRepr::Shared(bytes.clone())),
        }
    }
}

impl AsRef<[u8]> for KvBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl Deref for KvBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl Borrow<[u8]> for KvBytes {
    #[inline]
    fn borrow(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for KvBytes {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for KvBytes {}

impl Hash for KvBytes {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

impl fmt::Debug for KvBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_slice().fmt(f)
    }
}

impl From<Vec<u8>> for KvBytes {
    #[inline]
    fn from(vec: Vec<u8>) -> Self {
        Self(KvBytesRepr::Shared(Bytes::from(vec)))
    }
}

/// Key and value byte-length limits enforced synchronously before calling a driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageLimits {
    pub max_key_len: usize,
    pub max_value_len: usize,
}

/// One key-value pair passed to or returned by batch KV operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvEntry {
    pub key: KvKey,
    pub value: KvBytes,
}

/// Immediate result or background future returned by a `KvDriver` operation.
pub enum KvStep<T> {
    Ready(Result<T, KvError>),
    Pending(Pin<Box<dyn Future<Output = Result<T, KvError>> + Send + 'static>>),
}

/// Backend failure mapped to `Rapira\Kv\Exception\StorageException` on `Future::await()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvError(String);

impl KvError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    pub fn into_message(self) -> String {
        self.0
    }
}

impl fmt::Display for KvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KvError {}

/// One configured key-value storage backend.
///
/// The nine data operations (`get` through `clear`) accept `timeout: Option<Duration>`. `Some(d)`
/// replaces the storage's configured timeout for that call, whether shorter or longer; drivers
/// must not cap it at the configured timeout. `None` uses the configured timeout.
///
/// Waiting drivers start the deadline at method invocation (before the returned `KvStep::Pending`
/// future is first polled), cover connection wait, reconnect, and the backend reply, and return
/// `KvError` on expiry. Inline `KvStep::Ready` drivers may ignore `timeout`.
///
/// A write (`set`, `set_many`, `delete`, `delete_many`, `set_ttl`, `clear`) that fails with
/// `KvError` leaves an unknown outcome because the backend may have applied it in full or in part.
pub trait KvDriver: Send + Sync + 'static {
    /// Maximum key and value byte lengths accepted by this storage.
    fn limits(&self) -> StorageLimits;

    fn get(&self, timeout: Option<Duration>, key: &[u8]) -> KvStep<Option<KvBytes>>;
    fn get_many(&self, timeout: Option<Duration>, keys: Vec<KvKey>) -> KvStep<Vec<KvEntry>>;
    fn has(&self, timeout: Option<Duration>, key: &[u8]) -> KvStep<bool>;
    fn set(
        &self,
        timeout: Option<Duration>,
        key: &[u8],
        value: &[u8],
        ttl: Option<Duration>,
    ) -> KvStep<()>;
    fn set_many(
        &self,
        timeout: Option<Duration>,
        entries: Vec<KvEntry>,
        ttl: Option<Duration>,
    ) -> KvStep<()>;
    fn delete(&self, timeout: Option<Duration>, key: &[u8]) -> KvStep<()>;
    fn delete_many(&self, timeout: Option<Duration>, keys: &[&[u8]]) -> KvStep<()>;
    fn set_ttl(&self, timeout: Option<Duration>, key: &[u8], ttl: Option<Duration>)
    -> KvStep<bool>;
    fn clear(&self, timeout: Option<Duration>) -> KvStep<()>;
}

/// Validated storage configuration ready to start once the Tokio IO runtime is built.
pub trait PreparedStorage: Send + 'static {
    /// Starts the backend on `io` before PHP workers spawn.
    fn start(
        self: Box<Self>,
        io: &Handle,
        stop: watch::Receiver<bool>,
    ) -> anyhow::Result<Arc<dyn KvDriver>>;
}

/// Factory for one KV driver registered with `rapira_kv`.
pub trait KvDriverFactory: Send + Sync + 'static {
    /// Value of `driver = "..."` in `rapira.toml`.
    fn driver_name(&self) -> &'static str;

    /// Returns true when this driver needs a multi-thread Tokio IO runtime rather than the 1-thread control runtime.
    fn needs_io_runtime(&self) -> bool;

    /// Parses and validates driver-specific keys from `[kv.<storage_name>]`.
    fn resolve(
        &self,
        storage_name: &str,
        table: toml::Table,
        config_dir: &Path,
    ) -> anyhow::Result<Box<dyn PreparedStorage>>;
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;

    use super::*;

    fn hash_one<T: Hash + ?Sized>(val: &T) -> u64 {
        let mut h = DefaultHasher::new();
        val.hash(&mut h);
        h.finish()
    }

    #[test]
    fn kv_bytes_inline_and_shared_match_slice_eq_and_hash() {
        let empty = KvBytes::copy_from_slice(b"");
        assert!(empty.is_inline());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.clone(), KvBytes::from(Vec::new()));

        let short = KvKey::copy_from_slice(b"short-key");
        assert!(short.is_inline());
        assert_eq!(short.clone().as_slice(), b"short-key");

        let exact_slice = vec![b'k'; INLINE_CAP];
        let exact = KvBytes::copy_from_slice(&exact_slice);
        let shared = KvBytes::from(exact_slice.clone());
        assert!(exact.is_inline());
        assert!(!shared.is_inline());
        assert_eq!(exact, shared);
        assert_eq!(exact.clone(), shared);
        assert_eq!(hash_one(&exact), hash_one(&shared));
        assert_eq!(hash_one(&exact), hash_one(exact_slice.as_slice()));

        let large_slice = vec![b'z'; INLINE_CAP + 1];
        let large = KvBytes::copy_from_slice(&large_slice);
        assert!(!large.is_inline());
        assert_eq!(large.clone().as_slice(), large_slice.as_slice());
        assert_eq!(hash_one(&large), hash_one(large_slice.as_slice()));

        let err = KvError::new("backend failed");
        assert_eq!(err.to_string(), "backend failed");
        assert_eq!(err.into_message(), "backend failed");
    }
}
