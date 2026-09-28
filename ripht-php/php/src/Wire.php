<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Contract\Capability;
use Ripht\Contract\HasCapabilities;
use Ripht\Contract\IdentityKeyed;
use Ripht\Contract\Projectable;
use Ripht\Native\Fingerprint;

/**
 * Projects ANY `Projectable` into an inert, versioned wire value — the carrier
 * that lets a value cross a process, a fork, or a socket without carrying a live
 * reference. It reflects the constructor arguments BY NAME (so rehydration is
 * order-independent), stamps the schema version, mints an identity (the object's
 * own if it is `IdentityKeyed`, else a hash of class + args — always ⟂ outcome),
 * and records any declared required capabilities. It knows nothing about Units,
 * outcomes, or any framework concept; it is general.
 *
 * The produced shape: `{v, class, args, id, caps, fp}`. `fp` is the operation
 * fingerprint — a per-message MAC (P4 #7) over the canonical `{v, class, args, id,
 * caps}` body, minted by the Rust native so a wire that was forged, tampered with, or
 * replayed with attacker-chosen args is rejected at rehydration. `Registry::rehydrate`
 * is the far-side inverse: it verifies `fp` FIRST, then applies the allowlist.
 */
final class Wire
{
    /** The carrier schema version; `Registry` refuses a shape that does not match. */
    public const int VERSION = 1;

    /**
     * @return array{v: int, class: class-string, args: array<string, mixed>, id: string, caps: list<string>, fp: string}
     */
    public static function project(Projectable $value): array
    {
        $args = self::constructorArgs($value);

        /**
         * Mint each required capability to its wire token, then SORT the token strings
         * so the wire `caps` list is a deterministic function of the logical capability
         * SET — independent of the order `requiredCapabilities()` returns. The order MUST
         * be established here, at mint: {@see canonicalBody}'s recursive `ksort` sorts by
         * KEY only, which is a no-op on a list's values, so a value sort here is what makes
         * the MAC body stable. The wire `caps` stays `list<string>` — the MAC body shape
         * is unmoved; only its typed API source (`list<Capability>`) changed.
         */
        $caps = [];
        if ($value instanceof HasCapabilities) {
            foreach ($value->requiredCapabilities() as $capability) {
                $caps[] = self::capabilityToken($capability);
            }
            sort($caps);
        }

        $body = [
            'v' => self::VERSION,
            'class' => $value::class,
            'args' => $args,
            'id' => $value instanceof IdentityKeyed
                ? $value->identityKey()
                : self::derivedIdentity($value::class, $args),
            'caps' => $caps,
        ];

        /**
         * Mint the operation fingerprint over the canonical body and stamp it on. Mint
         * throws (via the Native adapter) when no secret is loaded or the body cannot
         * canonicalize — a wire that cannot be authenticated must not cross, exactly as
         * a non-wire-safe arg throws above. `fp` is never part of its own canon.
         */
        $body['fp'] = new Fingerprint()->mint(self::canonicalBody($body));

        return $body;
    }

    /**
     * The wire token for a capability — `FQCN::CaseName`
     * (e.g. `Ripht\Fixtures\FileCapability::Read`). THE single source of truth for
     * the capability wire format: {@see project} mints tokens with it, and {@see
     * Registry} serializes its GRANTED caps with it, so the mint-side and check-side
     * bytes are byte-identical. That identity is a SECURITY requirement — a divergence
     * would silently mis-match the capability gate.
     *
     * Uses `->name`, never `->value`: the {@see Capability} interface guarantees only
     * `\UnitEnum`, so `->name` is the one identifier every implementer has (a pure enum
     * has no `->value`; a backed one's token is still its case name, not its scalar).
     * The FQCN prefix keeps it collision-free across two enums that each define a
     * same-named case (e.g. both a `Read`).
     */
    public static function capabilityToken(Capability $cap): string
    {
        return $cap::class . '::' . $cap->name;
    }

    /**
     * The INJECTIVE canonical byte form of a wire body — the exact bytes the operation
     * fingerprint MAC is computed over, at BOTH mint and verify, so the two are
     * byte-identical. It is a SINGLE `json_encode` of the recursively key-sorted body
     * (`ksort` at every array level), EXCLUDING `fp`. Injectivity is a security
     * requirement: two DISTINCT bodies must never produce the same bytes, or a collision
     * forges a wire without the secret. A single typed JSON document is injective — JSON
     * is self-delimiting (quotes, brackets) and type-distinguishing (`"1"` is not `1`) —
     * whereas a delimiter concat (`class . '|' . …`) blurs field boundaries and is only
     * identity-grade (that is why {@see derivedIdentity} is NOT reused here).
     *
     * `json_encode` CAN fail — a NAN/INF float or a malformed-UTF-8 string passes the
     * wire-safe scalar check yet is unencodable. `JSON_THROW_ON_ERROR` turns that into a
     * loud `JsonException` rather than a silent empty canon that would collide every
     * unencodable body onto one MAC; `JSON_PARTIAL_OUTPUT_ON_ERROR` (which would mask a
     * failure into partial output) is deliberately never used. The flags are fixed and
     * identical at both ends. The input is the in-memory (decoded) body, never raw wire
     * bytes, so PHP's `"1"`-key normalization is identical at mint and verify.
     *
     * @param array<string, mixed> $body
     *
     * @throws \JsonException when the body carries an unencodable value.
     */
    public static function canonicalBody(array $body): string
    {
        unset($body['fp']);
        self::ksortRecursive($body);

        return json_encode($body, JSON_THROW_ON_ERROR);
    }

    /**
     * Sort an array by key IN PLACE at every level, so `json_encode` produces one
     * canonical byte sequence regardless of the order keys were inserted. Recurses into
     * every nested array (the args map, the caps list, and any array-valued arg).
     *
     * @param array<array-key, mixed> $value
     */
    private static function ksortRecursive(array &$value): void
    {
        ksort($value);
        foreach ($value as &$element) {
            if (is_array($element)) {
                self::ksortRecursive($element);
            }
        }
        unset($element);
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
