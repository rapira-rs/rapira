<?php

declare(strict_types=1);

$worker = bin2hex(random_bytes(8));
$client = \Rapira\Kv\get_client();
$store = $client->getStorage('cache');

while (\Rapira\handle_request(static function () use ($worker, $client, $store): bool {
    $same = (\Rapira\Kv\get_client() === $client && $client->getStorage('cache') === $store);
    $path = parse_url($_SERVER['REQUEST_URI'] ?? '', PHP_URL_PATH);
    if ($path === '/put-hold') {
        $store->set('worker_key', 'from:' . $worker)->await();
        file_put_contents($_GET['ready'], '1');
        $deadline = microtime(true) + 5.0;
        while (!file_exists($_GET['release']) && microtime(true) < $deadline) {
            usleep(5_000);
        }
        echo ($same ? 'stored:' : 'diff:') . $worker;
    } else {
        $val = $store->get('worker_key')->await() ?? 'missing';
        echo ($same ? 'same:' : 'diff:') . $worker . ':' . $val;
    }
    return true;
})) {
}
