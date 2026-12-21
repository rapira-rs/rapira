<?php

$d = \Rapira\get_dispatcher();
try {
    while (true) {
        $ex = $d->receive();
        parse_str(parse_url($ex->getRequest()->target, PHP_URL_QUERY) ?: '', $q);
        if (isset($q['drop'])) {
            ini_set('default_mimetype', '');
            ini_set('precision', '5');
        }
        $ex->writeBody(
            'default_mimetype=' . var_export(ini_get('default_mimetype'), true)
            . ' precision=' . ini_get('precision')
        );
    }
} catch (\Rapira\Exception\ClosedException) {
}
