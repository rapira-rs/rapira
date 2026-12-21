<?php

declare(strict_types=1);

$d = \Rapira\get_dispatcher();
$worker = bin2hex(random_bytes(8));
$client = \Rapira\Kv\get_client();
$sameClient = \Rapira\Kv\get_client();
$zeta = $client->getStorage('zeta');
$alpha = $client->getStorage('alpha');

while (true) {
    try {
        $ex = $d->receive();
    } catch (\Rapira\Exception\ClosedException) {
        break;
    }

    $target = $ex->getRequest()->target;

    if ($target === '/contract') {
        $checks = [];
        $checks['same_client'] = ($client === $sameClient);
        $checks['same_storage'] = ($zeta === $client->getStorage('zeta'));
        $checks['names'] = $client->getStorageNames();
        $checks['zeta_name'] = $zeta->name();
        $checks['alpha_name'] = $alpha->name();

        // Missing storage throws NoStorageError (\Error + RapiraThrowable).
        try {
            $client->getStorage('missing');
            $checks['no_storage'] = 'none';
        } catch (\Rapira\Kv\Exception\NoStorageError $e) {
            $checks['no_storage'] = ($e instanceof \Error && $e instanceof \Rapira\Exception\RapiraThrowable) ? 'ok' : 'bad-hierarchy';
        }

        // Absent vs empty string vs binary NUL bytes.
        $checks['absent_get'] = $zeta->get('missing')->await();
        $checks['absent_has'] = $zeta->has('missing')->await();
        $fSet = $zeta->set('empty', '');
        $checks['inline_complete'] = $fSet->isComplete();
        $checks['set_ret'] = $fSet->await();
        $checks['set_repeat'] = $fSet->await();
        $checks['empty_get'] = $zeta->get('empty')->await();
        $checks['empty_has'] = $zeta->has('empty')->await();

        $binKey = "bin\0key";
        $binVal = "a\0b\xff";
        $zeta->set($binKey, $binVal)->await();
        $checks['bin_roundtrip'] = ($zeta->get($binKey)->await() === $binVal);

        // setMany + getMany order + canonical integer key conversion + 1-byte '-' key + empty batches.
        $zeta->setMany(['-' => 'dash', '42' => 'answer', 'first' => '1', 'second' => '2'])->await();
        $gotMany = $zeta->getMany(['-', 'second', 'absent', '42', 'first'])->await();
        $checks['many_keys'] = array_keys($gotMany);
        $checks['many_key_42_is_int'] = (array_keys($gotMany)[2] === 42);
        $checks['many_vals'] = array_values($gotMany);
        $checks['empty_get_many'] = $zeta->getMany([])->await();
        $checks['empty_set_many'] = $zeta->setMany([])->await();
        $checks['empty_del_many'] = $zeta->deleteMany([])->await();

        // delete + deleteMany (absent keys are not errors).
        $zeta->delete('first')->await();
        $zeta->delete('never-existed')->await();
        $zeta->deleteMany(['second', 'nope'])->await();
        $checks['after_del'] = [
            $zeta->has('first')->await(),
            $zeta->has('second')->await(),
            $zeta->has('42')->await(),
        ];

        // TTL expiry + setTtl transitions (separate fresh expired keys for get, has, and setTtl).
        $checks['set_ttl_missing'] = $zeta->setTtl('no-such-key', 500_000)->await();
        $zeta->set('temp_get', 'v', 30_000)->await();
        $checks['set_ttl_clear'] = $zeta->setTtl('temp_get', null)->await();
        $checks['set_ttl_short'] = $zeta->setTtl('temp_get', 20_000)->await();
        $zeta->set('temp_has', 'v', 20_000)->await();
        $zeta->set('temp_ttl', 'v', 20_000)->await();
        usleep(35_000);
        $checks['expired_get'] = $zeta->get('temp_get')->await();
        $checks['expired_has'] = $zeta->has('temp_has')->await();
        $checks['expired_set_ttl'] = $zeta->setTtl('temp_ttl', 500_000)->await();
        $checks['expired_set_ttl_absent'] = $zeta->get('temp_ttl')->await();

        // clear() is immediate and scoped to zeta only (alpha stays intact).
        $alpha->set('keep', 'alive')->await();
        $zeta->set('drop_me', 'now')->await();
        $zeta->clear()->await();
        $checks['after_clear_zeta'] = $zeta->get('drop_me')->await();
        $checks['after_clear_alpha'] = $alpha->get('keep')->await();

        // withTimeout(): reflection signature, immutability, chaining, PHP_INT_MAX, and CRUD.
        $ifaceRef = new \ReflectionMethod(\Rapira\Kv\KvStorage::class, 'withTimeout');
        $implRef = new \ReflectionMethod($zeta, 'withTimeout');
        $ifaceRet = $ifaceRef->getReturnType();
        $implRet = $implRef->getReturnType();
        $ifaceParam = $ifaceRef->getParameters()[0];
        $implParam = $implRef->getParameters()[0];
        $checks['wt_reflection'] = [
            'iface_param_count' => $ifaceRef->getNumberOfParameters(),
            'iface_param_name' => $ifaceParam->getName(),
            'iface_param_type' => $ifaceParam->getType()?->getName(),
            'iface_param_nullable' => $ifaceParam->allowsNull(),
            'iface_param_optional' => $ifaceParam->isOptional(),
            'iface_return' => $ifaceRet?->getName(),
            'iface_return_nullable' => $ifaceRet?->allowsNull(),
            'impl_param_count' => $implRef->getNumberOfParameters(),
            'impl_param_name' => $implParam->getName(),
            'impl_param_type' => $implParam->getType()?->getName(),
            'impl_param_nullable' => $implParam->allowsNull(),
            'impl_param_optional' => $implParam->isOptional(),
            'impl_return' => $implRet?->getName(),
            'impl_return_nullable' => $implRet?->allowsNull(),
        ];

        $timed = $zeta->withTimeout(50_000);
        $reset = $timed->withTimeout(null);
        $maxTimeout = $zeta->withTimeout(PHP_INT_MAX);
        $checks['wt_immutability'] = [
            'timed_differs' => ($timed !== $zeta),
            'base_unchanged' => ($zeta === $client->getStorage('zeta')),
            'timed_name' => $timed->name(),
            'reset_differs_timed' => ($reset !== $timed),
            'reset_differs_base' => ($reset !== $zeta),
            'reset_name' => $reset->name(),
            'max_differs' => ($maxTimeout !== $zeta),
        ];
        $timed->set('wt_k', 'v_timed')->await();
        $checks['wt_crud'] = [
            'timed_get' => $timed->get('wt_k')->await(),
            'reset_get' => $reset->get('wt_k')->await(),
            'max_get' => $maxTimeout->get('wt_k')->await(),
        ];
        $timed->delete('wt_k')->await();

        // Synchronous argument validation throws immediately without sending.
        $valErrors = [];
        foreach ([
            'empty_get' => static fn() => $zeta->get(''),
            'empty_set' => static fn() => $zeta->set('', 'v'),
            'zero_ttl' => static fn() => $zeta->set('k', 'v', 0),
            'neg_ttl' => static fn() => $zeta->set('k', 'v', -10),
            'bad_set_ttl' => static fn() => $zeta->setTtl('k', 0),
            'bad_set_many_ttl' => static fn() => $zeta->setMany(['k' => 'v'], 0),
            'empty_get_many_item' => static fn() => $zeta->getMany(['ok', '']),
            'empty_set_many_key' => static fn() => $zeta->setMany(['' => 'v']),
            'bad_await_timeout' => static fn() => $fSet->await(-2),
            'oversized_value' => static fn() => $zeta->set('big', str_repeat('a', 2 * 1024 * 1024)),
            'wt_zero' => static fn() => $zeta->withTimeout(0),
            'wt_neg' => static fn() => $zeta->withTimeout(-1),
            'wt_int_min' => static fn() => $zeta->withTimeout(PHP_INT_MIN),
        ] as $label => $fn) {
            try {
                $fn();
                $valErrors[$label] = 'none';
            } catch (\ValueError) {
                $valErrors[$label] = 'ValueError';
            }
        }
        $checks['value_errors'] = $valErrors;

        $typeErrors = [];
        foreach ([
            'get_many_int' => static fn() => $zeta->getMany([123]),
            'set_many_int_val' => static fn() => $zeta->setMany(['k' => 123]),
            'del_many_null' => static fn() => $zeta->deleteMany([null]),
            'wt_string' => static fn() => $zeta->withTimeout('100'),
        ] as $label => $fn) {
            try {
                $fn();
                $typeErrors[$label] = 'none';
            } catch (\TypeError) {
                $typeErrors[$label] = 'TypeError';
            }
        }
        $checks['type_errors'] = $typeErrors;

        try {
            $zeta->withTimeout(...[]);
            $checks['wt_missing_arg'] = 'none';
        } catch (\ArgumentCountError) {
            $checks['wt_missing_arg'] = 'ArgumentCountError';
        }

        // Clone hardening on client, storage, derived storage, and future.
        $cloneBlocked = 0;
        foreach ([$client, $zeta, $timed, $fSet] as $obj) {
            try {
                clone $obj;
            } catch (\Error) {
                $cloneBlocked++;
            }
        }
        $checks['clone_blocked'] = $cloneBlocked;

        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody(json_encode($checks, JSON_THROW_ON_ERROR), true);
        continue;
    }

    if (str_starts_with($target, '/write-hold?')) {
        parse_str(substr($target, strlen('/write-hold?')), $q);
        $alpha->set('shared', 'from:' . $worker)->await();
        file_put_contents($q['ready'], '1');
        $deadline = microtime(true) + 5.0;
        while (!file_exists($q['release']) && microtime(true) < $deadline) {
            usleep(5_000);
        }
        $ex->writeHead(200);
        $ex->writeBody($worker, true);
        continue;
    }

    if ($target === '/read') {
        $val = $alpha->get('shared')->await() ?? 'missing';
        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody(json_encode(['worker' => $worker, 'val' => $val], JSON_THROW_ON_ERROR), true);
        continue;
    }

    $ex->writeHead(404);
    $ex->writeBody('not found', true);
}
