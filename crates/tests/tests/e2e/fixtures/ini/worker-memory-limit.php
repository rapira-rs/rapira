<?php
$cycle_file = __DIR__ . '/cycle';
$cycle = file_exists($cycle_file) ? ((int) file_get_contents($cycle_file)) + 1 : 1;
file_put_contents($cycle_file, (string) $cycle);
ini_set('memory_limit', '16M');

$kept = [];

while (\Rapira\handle_request(static function () use ($cycle, &$kept): void {
    $spike = $_GET['spike'] ?? '';
    if ($spike === 'local') {
        ini_set('memory_limit', '64M');
        $buf = str_repeat('a', 20 * 1024 * 1024);
        unset($buf);
    } elseif ($spike === 'retain') {
        ini_set('memory_limit', '64M');
        $kept[] = str_repeat('b', 20 * 1024 * 1024);
    } elseif (isset($_GET['oom'])) {
        $buf = str_repeat('c', 20 * 1024 * 1024);
        echo 'unexpected=', strlen($buf);
        return;
    }
    echo 'cycle=', $cycle, ' limit=', ini_get('memory_limit');
})) {
}
