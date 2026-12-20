<?php
class BootHandler implements \SessionHandlerInterface
{
    private static array $data = [];
    public static int $calls = 0;

    public function open(string $path, string $name): bool
    {
        self::$calls++;
        return true;
    }

    public function close(): bool
    {
        self::$calls++;
        return true;
    }

    public function read(string $id): string|false
    {
        self::$calls++;
        return self::$data[$id] ?? '';
    }

    public function write(string $id, string $data): bool
    {
        self::$calls++;
        self::$data[$id] = $data;
        return true;
    }

    public function destroy(string $id): bool
    {
        self::$calls++;
        unset(self::$data[$id]);
        return true;
    }

    public function gc(int $max_lifetime): int|false
    {
        self::$calls++;
        return 0;
    }

    public function create_sid(): string
    {
        self::$calls++;
        return bin2hex(random_bytes(8));
    }

    public function validateId(string $id): bool
    {
        self::$calls++;
        return isset(self::$data[$id]);
    }
}

session_set_save_handler(new BootHandler(), true);

while (\Rapira\handle_request(static function (): void {
    if (isset($_GET['override'])) {
        ini_set('session.save_handler', 'files');
        echo 'save_handler=', ini_get('session.save_handler');
        return;
    }
    $err = '';
    set_error_handler(static function (int $no, string $msg) use (&$err): bool {
        $err .= $msg;
        return true;
    });
    try {
        session_id('boot-1');
        $ok = session_start();
        if ($ok) {
            $_SESSION['k'] = 'v';
            session_write_close();
        }
        echo 'save_handler=', ini_get('session.save_handler'),
            ' calls=', BootHandler::$calls,
            ' ', $ok ? 'SESSION_OK' : 'SESSION_FAIL';
    } catch (\Throwable $e) {
        echo 'EXCEPTION:', $e->getMessage();
    }
    restore_error_handler();
    if ($err !== '') {
        echo ' ERROR:', $err;
    }
})) {
}
