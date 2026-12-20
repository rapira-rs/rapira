<?php
while (\Rapira\handle_request(static function (): void {
    if (isset($_GET['hold'])) {
        set_time_limit(5);
        usleep(400_000);
        echo 'limit=', ini_get('max_execution_time');
        return;
    }
    if (isset($_GET['burn'])) {
        echo 'limit=', ini_get('max_execution_time'), "\n";
        flush();
        $deadline = microtime(true) + 3.0;
        $x = 0;
        while (microtime(true) < $deadline) {
            $x++;
        }
        echo 'finished=', $x;
        return;
    }
    echo 'limit=', ini_get('max_execution_time');
})) {
}
