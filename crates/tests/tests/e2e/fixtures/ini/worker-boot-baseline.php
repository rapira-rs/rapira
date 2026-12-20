<?php
$marker = __DIR__ . '/cycle-marker';
if (!file_exists($marker)) {
    file_put_contents($marker, '1');
    ini_set('default_mimetype', 'application/json');
    ini_set('precision', '10');
    error_reporting(E_ALL & ~E_DEPRECATED);
}

while (\Rapira\handle_request(static function (): void {
    if (isset($_GET['override'])) {
        ini_set('default_mimetype', '');
        ini_set('precision', '5');
        error_reporting(0);
    }
    $restored = '';
    if (isset($_GET['restore'])) {
        ini_set('precision', '6');
        ini_restore('precision');
        $restored = ' restored=' . ini_get('precision');
    }
    $mask = error_reporting();
    $mask_name = match ($mask) {
        E_ALL & ~E_DEPRECATED => 'boot',
        E_ALL => 'all',
        0 => 'zero',
        default => (string) $mask,
    };
    echo 'default_mimetype=', var_export(ini_get('default_mimetype'), true),
        ' precision=', ini_get('precision'),
        ' mask=', $mask_name,
        $restored;
})) {
}
