<?php

declare(strict_types=1);

$d = \Rapira\get_dispatcher();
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

        // setMany + getMany order + canonical integer key conversion + empty batches.
        $zeta->setMany(['42' => 'answer', 'first' => '1', 'second' => '2'])->await();
        $gotMany = $zeta->getMany(['second', 'absent', '42', 'first'])->await();
        $checks['many_keys'] = array_keys($gotMany);
        $checks['many_key_42_is_int'] = (array_keys($gotMany)[1] === 42);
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

        // TTL expiry + setTtl transitions.
        $checks['set_ttl_missing'] = $zeta->setTtl('no-such-key', 500_000)->await();
        $zeta->set('temp', 'v', 30_000)->await();
        $checks['set_ttl_clear'] = $zeta->setTtl('temp', null)->await();
        $checks['set_ttl_short'] = $zeta->setTtl('temp', 20_000)->await();
        usleep(35_000);
        $checks['expired_get'] = $zeta->get('temp')->await();
        $checks['expired_has'] = $zeta->has('temp')->await();
        $checks['expired_set_ttl'] = $zeta->setTtl('temp', 500_000)->await();

        // clear() is immediate and scoped to zeta only (alpha stays intact).
        $alpha->set('keep', 'alive')->await();
        $zeta->set('drop_me', 'now')->await();
        $zeta->clear()->await();
        $checks['after_clear_zeta'] = $zeta->get('drop_me')->await();
        $checks['after_clear_alpha'] = $alpha->get('keep')->await();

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
        ] as $label => $fn) {
            try {
                $fn();
                $typeErrors[$label] = 'none';
            } catch (\TypeError) {
                $typeErrors[$label] = 'TypeError';
            }
        }
        $checks['type_errors'] = $typeErrors;

        // Clone hardening on client, storage, and future.
        $cloneBlocked = 0;
        foreach ([$client, $zeta, $fSet] as $obj) {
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

    if ($target === '/write') {
        $alpha->set('shared', 'from-worker')->await();
        $ex->writeHead(200);
        $ex->writeBody('ok', true);
        continue;
    }

    if ($target === '/read') {
        $val = $alpha->get('shared')->await() ?? 'missing';
        $ex->writeHead(200);
        $ex->writeBody($val, true);
        continue;
    }

    $ex->writeHead(404);
    $ex->writeBody('not found', true);
}
