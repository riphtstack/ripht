<?php

declare(strict_types=1);

namespace Ripht\Testing;

/**
 * A value as plain, comparable data: scalars stay themselves, arrays keep their keys, and
 * an object becomes its class plus every property, including private and inherited ones.
 * A closure becomes its declaration site, its bound class and the variables it captured;
 * an enum case its name. Floats and non-UTF-8 strings become tagged strings, so the result
 * always crosses a process as JSON. Two values that project equal hold equal state.
 */
final class Projection
{
    private const int MAX_DEPTH = 32;

    public static function of(mixed $value): mixed
    {
        return self::project($value, [], 0);
    }

    /**
     * The path of the first place two projections differ, starting from `$path`, or null
     * when they are equal. Object wrappers are stepped through, so the path names the
     * property (`env.clock.at`), not the projection's own structure.
     */
    public static function firstDifference(mixed $left, mixed $right, string $path): ?string
    {
        if (!is_array($left) || !is_array($right)) {
            return $left === $right ? null : $path;
        }
        if (isset($left['@object'], $right['@object'], $left['props'], $right['props']) && $left['@object'] === $right['@object']) {
            return self::firstDifference($left['props'], $right['props'], $path);
        }
        foreach (array_keys($left + $right) as $key) {
            if (!array_key_exists($key, $left) || !array_key_exists($key, $right)) {
                return "{$path}.{$key}";
            }
            $difference = self::firstDifference($left[$key], $right[$key], "{$path}.{$key}");
            if ($difference !== null) {
                return $difference;
            }
        }

        return null;
    }

    /** @param array<int, true> $ancestors the objects on the path to `$value`, by id */
    private static function project(mixed $value, array $ancestors, int $depth): mixed
    {
        if ($depth > self::MAX_DEPTH) {
            return '@deep';
        }

        return match (true) {
            $value === null, is_bool($value), is_int($value) => $value,
            is_float($value) => 'float:' . var_export($value, true),
            is_string($value) => preg_match('//u', $value) === 1 ? $value : 'bytes:' . bin2hex($value),
            is_array($value) => array_map(static fn (mixed $item): mixed => self::project($item, $ancestors, $depth + 1), $value),
            $value instanceof \UnitEnum => ['@enum' => $value::class . '::' . $value->name],
            $value instanceof \Closure => self::closure($value, $ancestors, $depth),
            is_object($value) => self::object($value, $ancestors, $depth),
            default => ['@resource' => get_debug_type($value)],
        };
    }

    /**
     * @param array<int, true> $ancestors
     * @return array{'@closure': string, this: ?string, used: mixed}
     */
    private static function closure(\Closure $closure, array $ancestors, int $depth): array
    {
        $function = new \ReflectionFunction($closure);

        return [
            '@closure' => sprintf('%s:%d-%d', $function->getFileName() ?: $function->getName(), $function->getStartLine() ?: 0, $function->getEndLine() ?: 0),
            'this' => $function->getClosureThis() === null ? null : $function->getClosureThis()::class,
            'used' => self::project($function->getClosureUsedVariables(), $ancestors, $depth + 1),
        ];
    }

    /**
     * @param array<int, true> $ancestors
     * @return array{'@object': class-string, props?: mixed, cycle?: true}
     */
    private static function object(object $value, array $ancestors, int $depth): array
    {
        $id = spl_object_id($value);
        if (isset($ancestors[$id])) {
            return ['@object' => $value::class, 'cycle' => true];
        }
        $ancestors[$id] = true;

        $props = [];
        foreach (get_mangled_object_vars($value) as $mangled => $property) {
            $name = substr((string) $mangled, (int) strrpos("\0" . $mangled, "\0"));
            $props[$name] = self::project($property, $ancestors, $depth + 1);
        }
        ksort($props);

        return ['@object' => $value::class, 'props' => $props];
    }
}
