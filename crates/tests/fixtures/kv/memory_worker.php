<?php

declare(strict_types=1);

$client = \Rapira\Kv\get_client();
$store = $client->getStorage('cache');

while (\Rapira\handle_request(static function () use ($client, $store): bool {
    $same = (\Rapira\Kv\get_client() === $client && $client->getStorage('cache') === $store);
    if (($_SERVER['REQUEST_URI'] ?? '') === '/put') {
        $store->set('worker_key', 'shared-worker-val')->await();
        echo $same ? 'stored' : 'not-same';
    } else {
        $val = $store->get('worker_key')->await() ?? 'missing';
        echo ($same ? 'same:' : 'diff:') . $val;
    }
    return true;
})) {
}
