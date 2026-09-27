<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Contract\HasCapabilities;
use Ripht\Contract\IdentityKeyed;
use Ripht\Contract\Projectable;

/**
 * Projects ANY `Projectable` into an inert, versioned wire value — the carrier
 * that lets a value cross a process, a fork, or a socket without carrying a live
 * reference. It reflects the constructor arguments BY NAME (so rehydration is
 * order-independent), stamps the schema version, mints an identity (the object's
 * own if it is `IdentityKeyed`, else a hash of class + args — always ⟂ outcome),
 * and records any declared required capabilities. It knows nothing about Units,
 * outcomes, or any framework concept; it is general.
 *
 * The produced shape: `{v, class, args, id, caps}`. `Registry::rehydrate` is the
 * far-side inverse, gated by an allowlist.
 */
final class Wire
{
    /** The carrier schema version; `Registry` refuses a shape that does not match. */
    public const int VERSION = 1;

    /**
     * @return array{v: int, class: class-string, args: array<string, mixed>, id: string, caps: list<string>}
     */
    public static function project(Projectable $value): array
    {
        $args = self::constructorArgs($value);

        return [
            'v' => self::VERSION,
            'class' => $value::class,
            'args' => $args,
            'id' => $value instanceof IdentityKeyed
                ? $value->identityKey()
                : self::derivedIdentity($value::class, $args),
            'caps' => $value instanceof HasCapabilities ? $value->requiredCapabilities() : [],
        ];
    }

    /**
     * Reads each constructor parameter's value off the matching public property —
     * the projection contract: a Projectable's ctor args are wire-safe and readable
     * by name.
     *
     * @return array<string, mixed>
     */
    private static function constructorArgs(Projectable $value): array
    {
        $reflection = new \ReflectionClass($value);
        $constructor = $reflection->getConstructor();
        if ($constructor === null) {
            return [];
        }

        $args = [];
        foreach ($constructor->getParameters() as $parameter) {
            $name = $parameter->getName();
            $property = $reflection->getProperty($name);
            $argument = $property->getValue($value);
            self::assertWireSafe($value::class, $name, $argument);
            $args[$name] = $argument;
        }

        return $args;
    }

    /**
     * A Projectable's ctor args MUST be wire-safe: scalar, null, or an array of
     * wire-safe values. Wire is NON-RECURSIVE — it does not project a nested
     * Projectable or value object, so one must be decomposed to scalars/arrays or
     * carried by id and re-resolved far-side. A violation throws HERE, at
     * project-time, naming the offending argument — never a silent dead live-ref or
     * a cryptic serialization error downstream.
     */
    private static function assertWireSafe(string $class, string $name, mixed $argument): void
    {
        if ($argument === null || is_scalar($argument)) {
            return;
        }
        if (is_array($argument)) {
            foreach ($argument as $element) {
                self::assertWireSafe($class, $name, $element);
            }

            return;
        }

        throw new \InvalidArgumentException(sprintf(
            '%s::$%s is not wire-safe (%s). A Projectable\'s constructor arguments must be scalars, null, '
            . 'or arrays of those; decompose a nested object or carry it by id.',
            $class,
            $name,
            get_debug_type($argument),
        ));
    }

    /**
     * A stable identity minted from class + arguments (order-independent), for a
     * Projectable that does not supply its own. Independent of any outcome.
     *
     * @param array<string, mixed> $args
     */
    private static function derivedIdentity(string $class, array $args): string
    {
        ksort($args);

        return hash('xxh128', $class . '|' . json_encode($args, JSON_THROW_ON_ERROR));
    }
}
