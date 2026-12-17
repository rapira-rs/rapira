//! Key-value storage driver contract for Rapira.
//!
//! Mirrors `rapira_http_middleware`: driver crates depend only on this crate, with no PHP or SAPI
//! dependency. Each operation returns `KvStep<T>` so instant local drivers (`memory`) complete
//! inline without touching Tokio while async network (`redis`) and blocking disk drivers run on
//! the host runtime.

use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::runtime::Handle;
use tokio::sync::watch;

/// Key and value byte-length limits enforced synchronously before calling a driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageLimits {
    pub max_key_len: usize,
    pub max_value_len: usize,
}

/// One key-value pair passed to or returned by batch KV operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvEntry {
    pub key: Bytes,
    pub value: Bytes,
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
pub trait KvDriver: Send + Sync + 'static {
    /// Maximum key and value byte lengths accepted by this storage.
    fn limits(&self) -> StorageLimits;

    fn get(&self, key: Bytes) -> KvStep<Option<Bytes>>;
    fn get_many(&self, keys: Vec<Bytes>) -> KvStep<Vec<KvEntry>>;
    fn has(&self, key: Bytes) -> KvStep<bool>;
    fn set(&self, key: Bytes, value: Bytes, ttl: Option<Duration>) -> KvStep<()>;
    fn set_many(&self, entries: Vec<KvEntry>, ttl: Option<Duration>) -> KvStep<()>;
    fn delete(&self, key: Bytes) -> KvStep<()>;
    fn delete_many(&self, keys: Vec<Bytes>) -> KvStep<()>;
    fn set_ttl(&self, key: Bytes, ttl: Option<Duration>) -> KvStep<bool>;
    fn clear(&self) -> KvStep<()>;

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
