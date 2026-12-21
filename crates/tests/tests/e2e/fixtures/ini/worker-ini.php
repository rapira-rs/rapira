<?php

while (\Rapira\handle_request(static function (): void {
    if (isset($_GET['drop'])) {
        ini_set('default_mimetype', '');
        ini_set('precision', '5');
    }
    echo 'default_mimetype=', var_export(ini_get('default_mimetype'), true), ' precision=', ini_get('precision');
})) {
}
