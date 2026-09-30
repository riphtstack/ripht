<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * Whether a value is data a crossing can carry and read back as itself: `null`, a `bool`,
 * an `int`, a finite `float`, a valid UTF-8 `string`, a `BackedEnum` (crossing as its
 * value), or, recursively, an array or `\stdClass` of wire-safe values under valid UTF-8
 * keys or a `JsonSerializable` whose serialized form is wire-safe. JSON carries text only,
 * so a string or key that is not valid UTF-8 is not wire-safe. Every other object, a resource, a pure enum, and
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
            $value === null, is_bool($value), is_int($value) => true,
            is_string($value) => self::utf8($value),
            is_float($value) => is_finite($value),
            is_array($value) => self::entriesSafeAt($value, $depth),
            $value instanceof \BackedEnum => !is_string($value->value) || self::utf8($value->value),
            $value instanceof \UnitEnum => false,
            $value instanceof \JsonSerializable => self::serializedSafeAt($value, $depth),
            is_object($value) && $value::class === \stdClass::class => self::entriesSafeAt(get_object_vars($value), $depth),
            default => false,
        };
    }

    /**
     * Whether every key of `$entries` is an integer or valid UTF-8 and every value is wire-safe.
     *
     * @param array<array-key, mixed> $entries
     */
    private static function entriesSafeAt(array $entries, int $depth): bool
    {
        return array_all(
            $entries,
            static fn (mixed $item, int|string $key): bool => (is_int($key) || self::utf8($key)) && self::safeAt($item, $depth + 1),
        );
    }

    /** Whether `$text` is valid UTF-8; PCRE's `u` modifier refuses anything else. */
    private static function utf8(string $text): bool
    {
        return preg_match('//u', $text) === 1;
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
