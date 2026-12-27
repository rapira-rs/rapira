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

\Rapira\log('hostile-throwables', \Rapira\LogLevel::Error, [
    'bad' => $badFields,
    'ref' => $refPrev,
    'cycle' => $cyclic,
]);

echo 'logged';
