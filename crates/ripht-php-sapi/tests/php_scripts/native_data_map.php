<?php

declare(strict_types=1);

final class MagicObject
{
    public static int $calls = 0;
    public string $visible = 'value';

    public function __get(string $name): mixed
    {
        self::$calls++;

        return $name;
    }

    public function __serialize(): array
    {
        self::$calls++;

        return ['visible' => $this->visible];
    }

    public function __debugInfo(): array
    {
        self::$calls++;

        return ['visible' => $this->visible];
    }
}

final class HookedObject
{
    public static int $reads = 0;

    public string $value {
        get {
            self::$reads++;

            return 'hooked';
        }
    }
}

class StdClassChild extends stdClass
{
}

/** What the round trip throws for `$value`, or `null` when it returns. */
function refusal(mixed $value): ?string
{
    try {
        ripht_roundtrip_data_value($value);
    } catch (Error $error) {
        return $error->getMessage();
    }

    return null;
}

$checks = [];

$fromRust = ripht_make_data_map();
$fromRustValues = (array) $fromRust;
$checks['rust map is exact stdClass'] = get_class($fromRust) === stdClass::class;
$checks['rust map preserves byte-key order'] = array_map(
    base64_encode(...),
    array_keys($fromRustValues),
) === ['Zmlyc3Q=', 'YQBi', 'ZW1wdHk=', 'c2VxdWVuY2U=', 'YXJyYXk='];
$checks['rust map preserves binary key value'] = $fromRustValues["a\0b"] === 'binary';
$checks['rust empty map keeps identity'] = get_class($fromRustValues['empty']) === stdClass::class
    && (array) $fromRustValues['empty'] === [];
$checks['rust sequence remains array'] = is_array($fromRustValues['sequence'])
    && array_is_list($fromRustValues['sequence'])
    && $fromRustValues['sequence'] === [2, 3];
$checks['rust associative array remains array'] = is_array($fromRustValues['array'])
    && $fromRustValues['array'] === ['key' => 'value'];

$binaryKey = "php\0key";
$input = (object) [
    'second' => 2,
    $binaryKey => 'bytes',
    'first' => 1,
    'empty' => new stdClass(),
    'sequence' => [4, 5],
];
$roundtrip = ripht_roundtrip_data_value($input);
$roundtripValues = (array) $roundtrip;
$checks['php map returns exact stdClass'] = get_class($roundtrip) === stdClass::class;
$checks['php map preserves byte-key order'] = array_keys($roundtripValues)
    === ['second', $binaryKey, 'first', 'empty', 'sequence'];
$checks['php map preserves binary key value'] = $roundtripValues[$binaryKey] === 'bytes';
$checks['php empty map keeps identity'] = get_class($roundtripValues['empty']) === stdClass::class
    && (array) $roundtripValues['empty'] === [];
$checks['php nested sequence remains array'] = is_array($roundtripValues['sequence'])
    && $roundtripValues['sequence'] === [4, 5];

$checks['packed array remains array'] = ripht_roundtrip_data_value([1, 2]) === [1, 2];
$checks['associative array remains array'] = ripht_roundtrip_data_value(['a' => 1]) === ['a' => 1];
$checks['empty array remains array'] = ripht_roundtrip_data_value([]) === [];

$unsupportedObject = 'PHP value type object is not supported by this native bridge';
$checks['user object is refused'] = refusal(new MagicObject()) === $unsupportedObject;
$checks['magic methods are not invoked'] = MagicObject::$calls === 0;
$checks['property-hook object is refused'] = refusal(new HookedObject()) === $unsupportedObject;
$checks['property hooks are not invoked'] = HookedObject::$reads === 0;
$checks['stdClass subclass is refused'] = refusal(new StdClassChild()) === $unsupportedObject;
$checks['closure is refused'] = refusal(static fn (): null => null) === $unsupportedObject;

$resource = fopen('php://memory', 'r+');
$checks['resource is refused'] = refusal($resource)
    === 'PHP value type resource is not supported by this native bridge';
fclose($resource);

$cycle = new stdClass();
$cycle->self = $cycle;
$checks['map cycle is bounded'] = refusal($cycle)
    === 'PHP array nesting exceeds the native bridge limit';

echo json_encode($checks, JSON_THROW_ON_ERROR), "\n";
