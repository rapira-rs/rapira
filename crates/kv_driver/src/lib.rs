//! Key-value storage driver contract for Rapira.
//!
//! Mirrors `rapira_http_middleware`: driver crates depend only on this crate, with no PHP or SAPI
//! dependency. Each operation returns `KvStep<T>` so instant local drivers (`memory`) complete
//! inline without touching Tokio while async network (`redis`) and blocking disk drivers run on
//! the host runtime.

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

/// Maximum byte length stored inline in `KvKey` without heap allocation (fits 36-byte UUIDs in 40 B).
pub const KV_KEY_INLINE_CAP: usize = 38;

/// Maximum byte length stored inline in `KvBytes` without heap allocation or atomic refcounting.
pub const KV_BYTES_INLINE_CAP: usize = 64;

/// Owned byte buffer: inline up to `N` bytes with zero heap allocation or atomic refcounting,
/// falling back to refcounted `Bytes` above `N`.
#[derive(Clone)]
pub struct InlineBytes<const N: usize>(InlineBytesRepr<N>);

/// Owned KV key buffer (inline up to 38 bytes).
pub type KvKey = InlineBytes<KV_KEY_INLINE_CAP>;

/// Owned KV value buffer (inline up to 64 bytes).
pub type KvBytes = InlineBytes<KV_BYTES_INLINE_CAP>;

#[derive(Clone)]
enum InlineBytesRepr<const N: usize> {
    Inline { len: u8, buf: [MaybeUninit<u8>; N] },
    Shared(Bytes),
}

impl<const N: usize> InlineBytes<N> {
    /// Returns an empty inline buffer with no heap allocation.
    #[inline]
    pub const fn empty() -> Self {
        const {
            assert!(N <= u8::MAX as usize, "InlineBytes capacity must fit in u8");
        }
        Self(InlineBytesRepr::Inline {
            len: 0,
            buf: [MaybeUninit::uninit(); N],
        })
    }

    /// Copies `src` inline when `src.len() <= N`, or into a shared `Bytes` buffer.
    #[inline]
    pub fn copy_from_slice(src: &[u8]) -> Self {
        const {
            assert!(N <= u8::MAX as usize, "InlineBytes capacity must fit in u8");
        }
        if src.len() <= N {
            let mut out = Self(InlineBytesRepr::Inline {
                len: src.len() as u8,
                buf: [MaybeUninit::uninit(); N],
            });
            if let InlineBytesRepr::Inline { buf, .. } = &mut out.0 {
                // SAFETY: `src.len() <= N`, `src` and `buf` do not overlap, and `buf` holds `N` bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        src.as_ptr(),
                        buf.as_mut_ptr().cast::<u8>(),
                        src.len(),
                    );
                }
            }
            out
        } else {
            Self(InlineBytesRepr::Shared(Bytes::copy_from_slice(src)))
        }
    }

    /// Returns true when the bytes live inline without a heap allocation.
    #[inline]
    pub fn is_inline(&self) -> bool {
        matches!(self.0, InlineBytesRepr::Inline { .. })
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match &self.0 {
            InlineBytesRepr::Inline { len, buf } => {
                // SAFETY: `empty` sets `len` to 0 and `copy_from_slice` initializes `buf[..len]` with `len <= N`.
                unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), usize::from(*len)) }
            }
            InlineBytesRepr::Shared(bytes) => bytes.as_ref(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<const N: usize> AsRef<[u8]> for InlineBytes<N> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<const N: usize> Deref for InlineBytes<N> {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<const N: usize> Borrow<[u8]> for InlineBytes<N> {
    #[inline]
    fn borrow(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<const N: usize> PartialEq for InlineBytes<N> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> Eq for InlineBytes<N> {}

impl<const N: usize> Hash for InlineBytes<N> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

impl<const N: usize> fmt::Debug for InlineBytes<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_slice().fmt(f)
    }
}

impl<const N: usize> From<Bytes> for InlineBytes<N> {
    #[inline]
    fn from(bytes: Bytes) -> Self {
        Self(InlineBytesRepr::Shared(bytes))
    }
}

impl<const N: usize> From<Vec<u8>> for InlineBytes<N> {
    #[inline]
    fn from(vec: Vec<u8>) -> Self {
        Self(InlineBytesRepr::Shared(Bytes::from(vec)))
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
pub enum KvError {
    Timeout(String),
    Backend(String),
}

impl fmt::Display for KvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout(msg) | Self::Backend(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for KvError {}

/// One configured key-value storage backend.
///
/// The nine data operations (`get` through `clear`) accept `timeout: Option<Duration>`; `limits()`
/// and `shutdown()` do not. `Some(d)` replaces the storage's configured timeout for that call,
/// whether shorter or longer; drivers must not cap it at the configured timeout. `None` uses the
/// configured timeout.
///
/// Waiting drivers start the deadline at method invocation (before the returned `KvStep::Pending`
/// future is first polled), cover connection wait, reconnect, and the backend reply, and return
/// `KvError::Timeout` on expiry. Inline `KvStep::Ready` drivers may ignore `timeout`.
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
    fn delete_many(&self, timeout: Option<Duration>, keys: Vec<KvKey>) -> KvStep<()>;
    fn set_ttl(&self, timeout: Option<Duration>, key: &[u8], ttl: Option<Duration>)
    -> KvStep<bool>;
    fn clear(&self, timeout: Option<Duration>) -> KvStep<()>;

    /// Optional graceful shutdown hook (for example flushing local disk storage or closing pools).
    fn shutdown(&self) -> KvStep<()> {
        KvStep::Ready(Ok(()))
    }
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

/// Factory for one KV driver registered with `rapira_kv` (bundled or supplied by an embedding binary).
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
        let empty = KvBytes::empty();
        assert!(empty.is_inline());
        assert!(empty.is_empty());
        assert_eq!(empty.clone(), KvBytes::copy_from_slice(b""));

        let short_key = KvKey::copy_from_slice(b"short-key");
        assert!(short_key.is_inline());
        assert_eq!(short_key.clone().as_slice(), b"short-key");

        let exact_key_slice = vec![b'k'; KV_KEY_INLINE_CAP];
        let exact_key = KvKey::copy_from_slice(&exact_key_slice);
        assert!(exact_key.is_inline());
        assert_eq!(exact_key.as_slice(), exact_key_slice.as_slice());

        let long_key_slice = vec![b'k'; KV_KEY_INLINE_CAP + 1];
        let long_key = KvKey::copy_from_slice(&long_key_slice);
        assert!(!long_key.is_inline());
        assert_eq!(long_key.as_slice(), long_key_slice.as_slice());

        let small_slice = vec![b'a'; KV_BYTES_INLINE_CAP];
        let inline = KvBytes::copy_from_slice(&small_slice);
        let shared = KvBytes::from(Bytes::copy_from_slice(&small_slice));
        assert!(inline.is_inline());
        assert!(!shared.is_inline());
        assert_eq!(inline, shared);
        assert_eq!(inline.clone(), shared);
        assert_eq!(hash_one(&inline), hash_one(&shared));
        assert_eq!(hash_one(&inline), hash_one(small_slice.as_slice()));

        let large_slice = vec![b'z'; KV_BYTES_INLINE_CAP + 1];
        let large = KvBytes::copy_from_slice(&large_slice);
        assert!(!large.is_inline());
        assert_eq!(large.clone().as_slice(), large_slice.as_slice());
        assert_eq!(hash_one(&large), hash_one(large_slice.as_slice()));
    }
}
