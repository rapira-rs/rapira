<?php

declare(strict_types=1);

final class LazyGhostTarget
{
    public string $name = 'init';
}

$rc = new ReflectionClass(LazyGhostTarget::class);
$ghost = $rc->newLazyGhost(static function (LazyGhostTarget $instance): void {
    throw new RuntimeException('lazy-init-boom');
});

$hooked = new class {
    public string $visible = 'public-ok';

    private string $secretHook {
        get => 'private-secret';
    }

    protected string $protectedHook {
        get => 'protected-secret';
    }

    public string $publicHook {
        get => 'hooked-public';
    }
};

\Rapira\log('lazy-and-hooks', \Rapira\LogLevel::Error, [
    'ghost' => $ghost,
    'hooked' => $hooked,
    'keep' => true,
]);

echo 'logged';
