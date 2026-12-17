<?php

declare(strict_types=1);

$store = \Rapira\Kv\get_client()->getStorage('cache');
if (($_SERVER['REQUEST_URI'] ?? '') === '/put') {
    $store->set('classic_key', 'persisted-across-requests')->await();
    echo 'stored';
} else {
    echo $store->get('classic_key')->await() ?? 'missing';
}
