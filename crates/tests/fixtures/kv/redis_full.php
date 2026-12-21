<?php

declare(strict_types=1);

$client = \Rapira\Kv\get_client();
$s1 = $client->getStorage('s1');
$s2 = $client->getStorage('s2');
$raw = in_array('raw', $client->getStorageNames(), true) ? $client->getStorage('raw') : null;

while (\Rapira\handle_request(static function () use ($client, $s1, $s2, $raw): bool {
    $res = [];
    $res['names'] = $client->getStorageNames();

    // Clean start.
    $s1->clear()->await();
    $s2->clear()->await();
    if ($raw !== null) {
        $raw->clear()->await();
    }

    // Overlapping async writes across storages before awaiting.
    $w1 = $s1->set('k1', 'v1');
    $w2 = $s2->set('k1', 'v2');
    $w3 = $s1->set('empty', '');
    $w1->await();
    $w2->await();
    $w3->await();

    $r1 = $s1->get('k1');
    $r2 = $s2->get('k1');
    $rEmpty = $s1->get('empty');
    $rAbsent = $s1->get('missing');
    $res['overlap'] = [$r1->await(), $r2->await(), $rEmpty->await(), $rAbsent->await()];
    $res['has'] = [$s1->has('k1')->await(), $s1->has('missing')->await()];

    // setMany (no TTL and with TTL) + getMany order + integer key + 1-byte '-' key.
    $s1->setMany(['-' => 'dash', '42' => 'forty-two', 'a' => 'A', 'b' => 'B'])->await();
    $many = $s1->getMany(['-', 'b', 'missing', '42', 'a'])->await();
    $res['many_keys'] = array_keys($many);
    $res['many_42_int'] = (array_keys($many)[2] === 42);
    $res['many_vals'] = array_values($many);

    // Sub-millisecond TTL rounds up to 1ms (not deleted immediately) and then expires.
    $s1->setMany(['t1' => 'x', 't2' => 'y'], 50_000)->await();
    $res['ttl_set_many'] = $s1->get('t1')->await();
    usleep(80_000);
    $res['ttl_expired'] = $s1->get('t1')->await();

    // setTtl(key, null) on persistent key MUST return true, on volatile key clears TTL and returns true, on absent returns false.
    $s1->set('persist_test', 'p')->await();
    $res['set_ttl_null_on_persistent'] = $s1->setTtl('persist_test', null)->await();
    $res['set_ttl_absent'] = $s1->setTtl('absent_key', null)->await();
    $s1->set('volatile_test', 'v', 40_000)->await();
    $res['set_ttl_null_on_volatile'] = $s1->setTtl('volatile_test', null)->await();
    usleep(60_000);
    $res['volatile_survived'] = $s1->get('volatile_test')->await();

    // delete & deleteMany.
    $s1->delete('a')->await();
    $s1->deleteMany(['b', 'never'])->await();
    $res['after_del'] = [$s1->has('a')->await(), $s1->has('b')->await(), $s1->has('42')->await()];

    // Per-handle withTimeout() and null restore against real Redis.
    $s1Timed = $s1->withTimeout(1_000_000);
    $s1Timed->set('wt', 'ok')->await();
    $res['wt_get'] = $s1Timed->get('wt')->await();
    $res['wt_reset_get'] = $s1Timed->withTimeout(null)->get('wt')->await();

    // Prefix-scoped clear on s1 must NOT touch s2 on the same Redis DB.
    $s1->clear()->await();
    $res['s1_cleared'] = $s1->get('k1')->await();
    $res['s2_preserved'] = $s2->get('k1')->await();
    $s2->clear()->await();

    // Unprefixed dedicated DB clear (FLUSHDB ASYNC) runs only when explicitly opted in.
    if ($raw !== null) {
        $raw->set('db2_key', 'hello')->await();
        $raw->clear()->await();
        $res['raw_cleared'] = $raw->get('db2_key')->await();
    }

    header('Content-Type: application/json');
    echo json_encode($res, JSON_THROW_ON_ERROR);
    return true;
})) {
}
