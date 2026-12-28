<?php

declare(strict_types=1);

enum HostileUnitEnum
{
    case Alpha;
}

class HostileException extends Exception
{
    public function __construct()
    {
        parent::__construct('initial');
        $this->message = NAN;
        $this->code = HostileUnitEnum::Alpha;
    }
}

$badFields = new HostileException();

$inner = new RuntimeException('ref-inner', 9);
$outer = new Exception('ref-outer', 0, $inner);
$s = serialize([$inner, $outer]);
$s = str_replace("s:19:\"\0Exception\0previous\";r:2;", "s:19:\"\0Exception\0previous\";R:2;", $s);
[, $refPrev] = unserialize($s);

// Cyclic previous chain ($cycle->previous === $cycle) must terminate cleanly without repeating.
$cycleSeed = new Exception('cycle-node');
$cs = serialize($cycleSeed);
$cs = str_replace("s:19:\"\0Exception\0previous\";N;", "s:19:\"\0Exception\0previous\";r:1;", $cs);
$cyclic = unserialize($cs);

// Clearing $outer->previous during $prev->message normalization must keep $prev pinned.
class DetachingMessage implements JsonSerializable
{
    /** @var list<Exception> */
    public static array $churn = [];

    public function __construct(
        private Exception $outer,
        private ReflectionProperty $prevProp,
    ) {
    }

    public function jsonSerialize(): string
    {
        $this->prevProp->setValue($this->outer, null);
        for ($i = 0; $i < 64; $i++) {
            self::$churn[] = new Exception('reused-' . $i, 999);
        }
        return 'detached-message';
    }
}

$prevProp = new ReflectionProperty(Exception::class, 'previous');
$msgProp = new ReflectionProperty(Exception::class, 'message');
$detachingOuter = new Exception('detaching-outer', 1);
$detachingPrev = new Exception('placeholder', 42);
$msgProp->setValue($detachingPrev, new DetachingMessage($detachingOuter, $prevProp));
$prevProp->setValue($detachingOuter, $detachingPrev);
unset($detachingPrev);

\Rapira\log('hostile-throwables', \Rapira\LogLevel::Error, [
    'bad' => $badFields,
    'ref' => $refPrev,
    'cycle' => $cyclic,
    'detached' => $detachingOuter,
]);

echo 'logged';
