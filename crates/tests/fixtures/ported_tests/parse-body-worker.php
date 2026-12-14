<?php
$handler = static function (): void {
    $path = $_SERVER['REQUEST_URI'];
    if ($path === '/empty') {
        $before = count(get_resources('stream'));
        $first = file_get_contents('php://input');
        $opened = array_keys(get_resources('stream'));
        $second = file_get_contents('php://input');
        echo json_encode([$first, $second, count($opened) > $before, array_keys(get_resources('stream')) === $opened]);
        return;
    }
    if ($path === '/oversized') {
        $before = count(get_resources('stream'));
        $parsed = @request_parse_body(['post_max_size' => 1]);
        $after = count(get_resources('stream'));
        echo json_encode([$parsed, $after === $before, file_get_contents('php://input')]);
        return;
    }
    if ($path === '/read') {
        echo 'before ', strlen(file_get_contents('php://input')), "\n";
    }
    if ($path === '/partial' || $path === '/seek' || $path === '/limit') {
        $input = fopen('php://input', 'r');
        if ($path === '/seek') {
            fseek($input, 2);
        }
        echo 'before ', fread($input, 1), "\n";
    }
    if ($path === '/parts') {
        try {
            request_parse_body(['max_multipart_body_parts' => 1]);
        } catch (RequestParseBodyException) {
            echo 'remaining ', substr(file_get_contents('php://input'), -10), "\n";
        }
        return;
    }
    if ($path === '/reject') {
        try {
            request_parse_body(['post_max_size' => 1]);
        } catch (RequestParseBodyException) {
            $input = fopen('php://input', 'r');
            echo json_encode([fstat($input), fread($input, 4096), feof($input), fread($input, 1), feof($input)]);
        }
        return;
    }
    if ($path === '/limit') {
        $options = ['post_max_size' => 1];
        echo 'first ', implode(',', array_keys(@request_parse_body($options)[0])), "\n";
        echo 'after ', strlen(file_get_contents('php://input')), "\n";
        echo 'second ', implode(',', array_keys(@request_parse_body($options)[0])), "\n";
        return;
    }
    [$post, $files] = request_parse_body();
    foreach ($post as $name => $value) {
        echo "post $name ", strlen($value), "\n";
    }
    foreach ($files as $name => $file) {
        echo "file $name {$file['error']} {$file['size']}\n";
    }
    if ($path === '/partial') {
        $next = fopen('php://input', 'r');
        echo 'after ', strlen(fread($next, 8192)), ' eof=', (int)feof($next), "\n";
    } else {
        echo 'after ', strlen(file_get_contents('php://input')), "\n";
    }
    if (isset($input)) {
        echo 'remaining ', strlen(stream_get_contents($input)), "\n";
    }
    if (request_parse_body() !== [[], []]) {
        throw new RuntimeException('The second parse returned data');
    }
};
while (\Rapira\handle_request($handler)) {
    gc_collect_cycles();
}
