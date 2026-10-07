<?php

declare(strict_types=1);

namespace Ripht\Console;

use Ripht\Console\Exception\InvalidArgument;

/** @internal shared validation for public arrays and UTF-8 strings */
final class Validation
{
    public static function utf8(string $name, string $value): void
    {
        if (!mb_check_encoding($value, 'UTF-8')) {
            throw InvalidArgument::value($name, 'must be valid UTF-8');
        }
    }

    public static function nullableUtf8(string $name, ?string $value): void
    {
        if ($value !== null) {
            self::utf8($name, $value);
        }
    }

    /**
     * @return list<string>
     */
    public static function strings(string $name, mixed $values, bool $allowEmpty = true): array
    {
        if (!is_array($values) || !array_is_list($values) || (!$allowEmpty && $values === [])) {
            throw InvalidArgument::value($name, $allowEmpty ? 'must be a list' : 'must be a nonempty list');
        }
        foreach ($values as $value) {
            if (!is_string($value) || !mb_check_encoding($value, 'UTF-8')) {
                throw InvalidArgument::value($name, 'must contain only valid UTF-8 strings');
            }
        }

        return $values;
    }

    /**
     * @template T of object
     * @param class-string<T> $type
     * @return list<T>
     */
    public static function instances(string $name, mixed $values, string $type, bool $allowEmpty = true): array
    {
        if (!is_array($values) || !array_is_list($values) || (!$allowEmpty && $values === [])) {
            throw InvalidArgument::value($name, $allowEmpty ? 'must be a list' : 'must be a nonempty list');
        }
        foreach ($values as $value) {
            if (!$value instanceof $type) {
                throw InvalidArgument::value($name, "must contain only {$type}");
            }
        }

        return $values;
    }

    /**
     * @return list<int>
     */
    public static function indices(string $name, mixed $values, ?int $count = null): array
    {
        if (!is_array($values) || !array_is_list($values)) {
            throw InvalidArgument::value($name, 'must be a list');
        }
        $seen = [];
        foreach ($values as $value) {
            if (!is_int($value) || $value < 0 || ($count !== null && $value >= $count)) {
                $range = $count === null ? 'nonnegative indices' : "indices below {$count}";

                throw InvalidArgument::value($name, "must contain only {$range}");
            }
            if (isset($seen[$value])) {
                throw InvalidArgument::value($name, 'must not contain duplicate indices');
            }
            $seen[$value] = true;
        }

        return $values;
    }
}
