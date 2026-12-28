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
            $store->get('slow-1')->await();
            $res['base_timed_out'] = false;
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['base_timed_out'] = str_contains($e->getMessage(), 'timed out');
        }

        $long = $store->withTimeout(1_000_000);
        $res['long_val'] = $long->get('slow-2')->await();

        try {
            $store->get('slow-3')->await();
            $res['base_still_timed_out'] = false;
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['base_still_timed_out'] = str_contains($e->getMessage(), 'timed out');
        }

        try {
            $long->withTimeout(null)->get('slow-4')->await();
            $res['reset_timed_out'] = false;
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['reset_timed_out'] = str_contains($e->getMessage(), 'timed out');
        }

        $res['max_val'] = $store->withTimeout(PHP_INT_MAX)->get('slow-5')->await();

        $f = $long->get('slow-6');
        try {
            $f->await(20_000);
            $res['await_short_timed_out'] = false;
        } catch (\Rapira\Exception\TimeoutException) {
            $res['await_short_timed_out'] = true;
        }
        $res['await_after_short'] = $f->await();

        $chainedShort = $long->withTimeout(60_000);
        $res['chained_differs'] = ($chainedShort !== $long);
        try {
            $chainedShort->get('slow-7')->await();
            $res['chained_short_msg'] = 'none';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['chained_short_msg'] = $e->getMessage();
        }
        $res['long_after_chained'] = $long->get('slow-8')->await();

        echo json_encode($res, JSON_THROW_ON_ERROR);
        return true;
    }

    if ($uri === '/timeout-shorter') {
        $res = [];
        $fast = $store->withTimeout(60_000);
        $sync = $store->withTimeout(2_000_000);
        $drain = static function () use ($sync): void {
            if ($sync->get('sync')->await() !== 'sync') {
                throw new \RuntimeException('drain did not return sync sentinel');
            }
        };

        $t0 = hrtime(true);
        try {
            $fast->get('slow-get')->await();
            $res['read_msg'] = 'none';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['read_msg'] = $e->getMessage();
        }
        $res['read_ms'] = (hrtime(true) - $t0) / 1_000_000;
        $drain();

        $verbs = [
            'get_many' => static fn() => $fast->getMany(['slow-mget']),
            'has' => static fn() => $fast->has('slow-has'),
            'set' => static fn() => $fast->set('slow-set', 'v', 500_000),
            'set_no_ttl' => static fn() => $fast->set('slow-set-no-ttl', 'v'),
            'set_many' => static fn() => $fast->setMany(['slow-mset' => 'v'], 500_000),
            'set_many_no_ttl' => static fn() => $fast->setMany(['slow-mset-no-ttl' => 'v']),
            'delete' => static fn() => $fast->delete('slow-del'),
            'delete_many' => static fn() => $fast->deleteMany(['slow-mdel']),
            'set_ttl' => static fn() => $fast->setTtl('slow-ttl', 500_000),
            'set_ttl_null' => static fn() => $fast->setTtl('slow-persist', null),
            'clear' => static fn() => $fast->clear(),
        ];
        $res['verbs'] = [];
        foreach ($verbs as $name => $call) {
            try {
                $call()->await();
                $res['verbs'][$name] = 'none';
            } catch (\Rapira\Kv\Exception\StorageException $e) {
                $res['verbs'][$name] = $e->getMessage();
            }
            $drain();
        }

        try {
            $store->withTimeout(500)->get('slow-sub')->await();
            $res['sub_ms_msg'] = 'none';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['sub_ms_msg'] = $e->getMessage();
        }
        $drain();

        $f = $store->withTimeout(60_000)->get('slow-call');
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

    if ($uri === '/sentinel-timeout') {
        $res = [];
        try {
            $store->withTimeout(60_000)->get('slow-same')->await();
            $res['msg'] = 'none';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $res['msg'] = $e->getMessage();
        }
        echo json_encode($res, JSON_THROW_ON_ERROR);
        return true;
    }

    if ($uri === '/sentinel-get') {
        echo $store->get('after-failover')->await() ?? 'null';
        return true;
    }

    if ($uri === '/cluster-get') {
        echo $store->get('k')->await() ?? 'null';
        return true;
    }

    if ($uri === '/cluster-clear') {
        $store->clear()->await();
        echo 'cleared';
        return true;
    }

    if (str_starts_with($uri, '/kv-get')) {
        $key = $_GET['key'] ?? 'k';
        $target = isset($_GET['timeout']) ? $store->withTimeout((int) $_GET['timeout']) : $store;
        try {
            echo 'ok:' . ($target->get($key)->await() ?? 'null');
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            echo 'err:' . $e->getMessage();
        }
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
