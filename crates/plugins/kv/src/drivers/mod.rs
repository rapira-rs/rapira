//! Built-in KV storage drivers registered with `[kv]`.

pub(crate) mod memory;
pub(crate) mod redis;

use crate::driver::KvDriverFactory;

pub(crate) const DRIVERS: &[&dyn KvDriverFactory] =
    &[&memory::MemoryDriverFactory, &redis::RedisDriverFactory];
