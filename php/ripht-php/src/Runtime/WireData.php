<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * Whether a value is data a crossing can carry and read back as itself: `null`, a `bool`,
 * an `int`, a finite `float`, a `string`, a `BackedEnum` (crossing as its value), or,
 * recursively, an array or `\stdClass` of wire-safe values or a `JsonSerializable` whose
 * serialized form is wire-safe. Every other object, a resource, a pure enum, and
 * `INF`/`NAN` are not. A `jsonSerialize()` that throws leaves no serialized form, and
 * nesting past {@see DEPTH} is refused as `json_decode` would refuse it.
 *
 * {@see ProcessCodec::encodeCompletion} gates a reply value on it, and
 * {@see \Ripht\AppEntry} gates an app's config slice on it at construction.
 *
 * @internal
 */
final class WireData
{
    /** The nesting a wire body may reach: the depth a crossing decodes it back at. */
    public const int DEPTH = 512;

    public static function isSafe(mixed $value): bool
    {
        return self::safeAt($value, 0);
    }

    private static function safeAt(mixed $value, int $depth): bool
    {
        if ($depth > self::DEPTH) {
            return false;
        }

        return match (true) {
            $value === null, is_bool($value), is_int($value), is_string($value) => true,
            is_float($value) => is_finite($value),
            is_array($value) => array_all($value, static fn (mixed $item): bool => self::safeAt($item, $depth + 1)),
            $value instanceof \UnitEnum => $value instanceof \BackedEnum,
            $value instanceof \JsonSerializable => self::serializedSafeAt($value, $depth),
            is_object($value) && $value::class === \stdClass::class => array_all(
                get_object_vars($value),
                static fn (mixed $item): bool => self::safeAt($item, $depth + 1),
            ),
            default => false,
        };
    }

    /** Whether a `JsonSerializable`'s serialized form is wire-safe; a throw means it has none. */
    private static function serializedSafeAt(\JsonSerializable $value, int $depth): bool
    {
        try {
            $serialized = $value->jsonSerialize();
        } catch (\Throwable) {
            return false;
        }

        return self::safeAt($serialized, $depth + 1);
    }
}
