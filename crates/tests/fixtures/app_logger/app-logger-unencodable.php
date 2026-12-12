<?php

enum JsonCase implements JsonSerializable
{
    case Valid;

    public function jsonSerialize(): string
    {
        return 'encoded';
    }
}

// Values that json_encode cannot represent. They must not throw or lose the record, so PHP runs on to the echo.
$fh = fopen('php://memory', 'rb');
$nan = NAN;
$values = [0, &$nan, INF, \Rapira\LogLevel::Debug, JsonCase::Valid, new RuntimeException()];

$object = (object) ['bad' => NAN, 'enum' => \Rapira\LogLevel::Debug, 'ok' => 0];
$slot = null;
$serializer = new class($slot) implements JsonSerializable {
    public function __construct(private mixed &$slot) {}

    public int $calls = 0;

    public function jsonSerialize(): mixed
    {
        ++$this->calls;
        $this->slot = null;
        return INF;
    }
};
$slot = $serializer;

\Rapira\log('hostile', \Rapira\LogLevel::Error, [
    'keep' => 'visible',
    'zero' => 0,
    'object' => $object,
    'from_json' => &$slot,
    'json_enum' => JsonCase::Valid,
    'closure' => static fn (): int => 1,
    'resource' => $fh,
    'nan' => NAN,
    'inf' => INF,
    'negative_inf' => -INF,
    'nested' => ['values' => &$values],
    // Raw bytes from the wire. Invalid UTF-8 is the usual json_encode failure.
    'bytes' => "\xC3\x28\xA0\xA1",
    // A pure enum is not JsonSerializable and has no backing value.
    'pure_enum' => \Rapira\LogLevel::Debug,
]);

fclose($fh);
echo $serializer->calls === 1 && $slot === null
    && is_nan($object->bad) && $object->enum === \Rapira\LogLevel::Debug
    && is_nan($nan) && $values[3] === \Rapira\LogLevel::Debug ? 'logged' : 'context changed';
