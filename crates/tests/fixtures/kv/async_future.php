<?php

declare(strict_types=1);

$store = \Rapira\Kv\get_client()->getStorage('mock');

while (\Rapira\handle_request(static function () use ($store): bool {
    $uri = $_SERVER['REQUEST_URI'] ?? '/';
    if ($uri === '/slow-error') {
        $f = $store->get('slow-err');
        $notComplete = !$f->isComplete();

        $timedOutZero = false;
        try {
            $f->await(0);
        } catch (\Rapira\Exception\TimeoutException) {
            $timedOutZero = true;
        }

        $firstEx = null;
        try {
            $f->await();
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $firstEx = $e;
        }

        $secondEx = null;
        try {
            $f->await(0);
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $secondEx = $e;
        }

        echo json_encode([
            'not_complete_initially' => $notComplete,
            'await_zero_timed_out' => $timedOutZero,
            'complete_after_await' => $f->isComplete(),
            'got_storage_exception' => ($firstEx instanceof \Rapira\Kv\Exception\StorageException),
            'same_exception_instance' => ($firstEx !== null && $firstEx === $secondEx),
        ], JSON_THROW_ON_ERROR);
        return true;
    }

    if ($uri === '/backend-timeout') {
        $f = $store->get('hang');
        try {
            $f->await();
            echo 'unexpected';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            echo 'storage-timeout:' . (str_contains($e->getMessage(), 'timed out') ? 'yes' : $e->getMessage());
        }
        return true;
    }

    if ($uri === '/unawaited-error') {
        // Start a failing operation and drop the Future without awaiting it.
        $store->get('unawaited-fail');
        echo 'dropped';
        return true;
    }

    if ($uri === '/unawaited-hang') {
        // Leave an unawaited backend operation pending so server shutdown must drain it.
        $store->get('drain-hang');
        echo 'spawned';
        return true;
    }

    echo 'ok';
    return true;
})) {
}
