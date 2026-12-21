<?php

/** @generate-class-entries */

namespace Rapira\Kv {
    /**
     * Get the KV plugin's handle. Returns the same instance for the life of the process.
     *
     * @throws \Rapira\Exception\NoClientError The host does not run the KV plugin.
     */
    function get_client(): KvClient {}

    /** The KV plugin's handle: the storages configured under `[kv]` in `rapira.toml`. */
    interface KvClient
    {
        /**
         * The storage configured under $name. Same instance for the life of the process.
         *
         * @throws Exception\NoStorageError Nothing is configured under $name.
         */
        public function getStorage(string $name): KvStorage;

        /** @return list<non-empty-string> Every configured storage, in configuration order. */
        public function getStorageNames(): array;
    }

    /** One configured key-value storage, whatever its driver. */
    interface KvStorage
    {
        /** The storage's name in `rapira.toml`. */
        public function name(): string;

        /**
         * Return a new handle for this storage bounded by $timeout microseconds.
         * Passing null restores the configured timeout. The original handle does not change.
         *
         * @throws \ValueError $timeout is less than 1.
         */
        public function withTimeout(?int $timeout): static;

        /** @return \Rapira\Future<string|null> */
        public function get(string $key): \Rapira\Future;

        /** @return \Rapira\Future<array<array-key, string>> */
        public function getMany(array $keys): \Rapira\Future;

        /** @return \Rapira\Future<bool> */
        public function has(string $key): \Rapira\Future;

        /** @return \Rapira\Future<null> */
        public function set(string $key, string $value, ?int $ttl = null): \Rapira\Future;

        /** @return \Rapira\Future<null> */
        public function setMany(array $values, ?int $ttl = null): \Rapira\Future;

        /** @return \Rapira\Future<null> */
        public function delete(string $key): \Rapira\Future;

        /** @return \Rapira\Future<null> */
        public function deleteMany(array $keys): \Rapira\Future;

        /** @return \Rapira\Future<bool> */
        public function setTtl(string $key, ?int $ttl): \Rapira\Future;

        /** @return \Rapira\Future<null> */
        public function clear(): \Rapira\Future;
    }
}

namespace Rapira\Kv\Exception {
    /** KvClient::getStorage() was asked for a name `rapira.toml` does not configure. */
    class NoStorageError extends \Error implements \Rapira\Exception\RapiraThrowable
    {
    }

    /** The backend did not carry out an operation: unreachable, refused it, or timed out. */
    class StorageException extends \RuntimeException implements \Rapira\Exception\RapiraThrowable
    {
    }
}

namespace Rapira\Internal\Kv {
    /**
     * The extension's implementation of \Rapira\Kv\KvClient. Host-created.
     *
     * @strict-properties
     * @not-serializable
     */
    final class KvClient implements \Rapira\Kv\KvClient
    {
        /**
         * Host-created.
         *
         * @implementation-alias rapira_sapi_host_created
         */
        private function __construct() {}

        public function getStorage(string $name): \Rapira\Kv\KvStorage {}

        public function getStorageNames(): array {}
    }

    /**
     * The extension's implementation of \Rapira\Kv\KvStorage. Host-created.
     *
     * @strict-properties
     * @not-serializable
     */
    final class KvStorage implements \Rapira\Kv\KvStorage
    {
        /**
         * Host-created.
         *
         * @implementation-alias rapira_sapi_host_created
         */
        private function __construct() {}

        public function name(): string {}

        public function withTimeout(?int $timeout): static {}

        public function get(string $key): \Rapira\Future {}

        public function getMany(array $keys): \Rapira\Future {}

        public function has(string $key): \Rapira\Future {}

        public function set(string $key, string $value, ?int $ttl = null): \Rapira\Future {}

        public function setMany(array $values, ?int $ttl = null): \Rapira\Future {}

        public function delete(string $key): \Rapira\Future {}

        public function deleteMany(array $keys): \Rapira\Future {}

        public function setTtl(string $key, ?int $ttl): \Rapira\Future {}

        public function clear(): \Rapira\Future {}
    }
}
