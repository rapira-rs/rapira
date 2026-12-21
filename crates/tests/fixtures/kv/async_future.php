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

    if ($uri === '/timeout-longer') {
        $res = [];
        try {
            $store->get('slow-ok')->await();
            $res['base_timed_out'] = false;
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['base_timed_out'] = str_contains($e->getMessage(), 'timed out');
        }

        $long = $store->withTimeout(1_000_000);
        $res['long_val'] = $long->get('slow-ok')->await();

        try {
            $store->get('slow-ok')->await();
            $res['base_still_timed_out'] = false;
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['base_still_timed_out'] = str_contains($e->getMessage(), 'timed out');
        }

        try {
            $long->withTimeout(null)->get('slow-ok')->await();
            $res['reset_timed_out'] = false;
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['reset_timed_out'] = str_contains($e->getMessage(), 'timed out');
        }

        $res['max_val'] = $store->withTimeout(PHP_INT_MAX)->get('slow-ok')->await();

        $f = $long->get('slow-ok');
        try {
            $f->await(20_000);
            $res['await_short_timed_out'] = false;
        } catch (\Rapira\Exception\TimeoutException) {
            $res['await_short_timed_out'] = true;
        }
        $res['await_after_short'] = $f->await();

        echo json_encode($res, JSON_THROW_ON_ERROR);
        return true;
    }

    if ($uri === '/timeout-shorter') {
        $res = [];
        $fast = $store->withTimeout(60_000);

        $t0 = hrtime(true);
        try {
            $fast->get('slow-ok')->await();
            $res['read_msg'] = 'none';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['read_msg'] = $e->getMessage();
        }
        $res['read_ms'] = (hrtime(true) - $t0) / 1_000_000;

        try {
            $fast->set('slow-write', 'v')->await();
            $res['set_msg'] = 'none';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['set_msg'] = $e->getMessage();
        }

        try {
            $fast->delete('slow-del')->await();
            $res['del_msg'] = 'none';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['del_msg'] = $e->getMessage();
        }

        try {
            $store->withTimeout(500)->get('slow-ok')->await();
            $res['sub_ms_msg'] = 'none';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['sub_ms_msg'] = $e->getMessage();
        }

        $f = $store->withTimeout(60_000)->get('slow-ok');
        usleep(110_000);
        $res['call_time_complete'] = $f->isComplete();
        try {
            $f->await(0);
            $res['call_time_await_zero'] = 'none';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['call_time_await_zero'] = 'StorageException:' . $e->getMessage();
        } catch (\Rapira\Exception\TimeoutException) {
            $res['call_time_await_zero'] = 'TimeoutException';
        }

        echo json_encode($res, JSON_THROW_ON_ERROR);
        return true;
    }

    if ($uri === '/timeout-reconnect') {
        $res = [];
        try {
            $store->get('drop-and-stall')->await();
            $res['dropped'] = false;
        } catch (\Rapira\Kv\Exception\StorageException) {
            $res['dropped'] = true;
        }

        $t0 = hrtime(true);
        try {
            $store->withTimeout(80_000)->get('after-drop')->await();
            $res['reconnect_msg'] = 'none';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['reconnect_msg'] = $e->getMessage();
        }
        $res['reconnect_ms'] = (hrtime(true) - $t0) / 1_000_000;

        echo json_encode($res, JSON_THROW_ON_ERROR);
        return true;
    }

    echo 'ok';
    return true;
})) {
}
