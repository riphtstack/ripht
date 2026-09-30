<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Contract\Capability;
use Ripht\Contract\Projectable;
use Ripht\Native\Fingerprint;
use Ripht\Native\FingerprintCheck;
use Ripht\Outcome\Refused;

/**
 * The far-side inverse of {@see Wire}: an allowlist that decides whether a wire
 * value may be rebuilt here, and rebuilds it BY NAME when it may. The allowlist IS
 * the capability gate — a class must be declared, and every capability the wire
 * value asks for must have been granted, or rehydration returns a `Refused` VALUE.
 * It never instantiates a class it was not told to, and never throws on a refusal.
 *
 * Refusal reasons: `fingerprint_invalid` · `fingerprint_unavailable` ·
 * `fingerprint_uncanonicalizable` · `version_skew` · `undeclared` · `missing` ·
 * `not_projectable` · `ungranted` · `rehydrate_failed`.
 */
final class Registry
{
    /** @var array<class-string, list<Capability>> declared class => the capabilities it is granted */
    private array $granted = [];

    /**
     * Allow `$class` to be rehydrated here, granting it `$grantedCaps`. (PHP 8
     * accepts the keyword `declare` as a method name.)
     *
     * @param class-string      $class
     * @param list<Capability>  $grantedCaps
     */
    public function declare(string $class, array $grantedCaps = []): void
    {
        $this->granted[$class] = $grantedCaps;
    }

    /**
     * The declared classes and the capability tokens each is granted, sorted, so two
     * registries that allow the same things compare equal.
     *
     * @return array<class-string, list<string>>
     */
    public function manifest(): array
    {
        $manifest = [];
        foreach ($this->granted as $class => $caps) {
            $tokens = array_map(Wire::capabilityToken(...), $caps);
            sort($tokens);
            $manifest[$class] = $tokens;
        }
        ksort($manifest);

        return $manifest;
    }

    /**
     * Rebuild a wire value, or refuse it as a value. Every gate is checked before
     * a single object is constructed. The return is the rebuilt object, or a
     * `Refused` (itself an object — the return type is `object` because PHP forbids
     * `object|<class>`; branch on `instanceof Refused`).
     *
     * @param array{v?: int, class?: string, args?: array<string, mixed>, id?: string, caps?: list<string>, fp?: string} $wire
     */
    public function rehydrate(array $wire): object
    {
        $class = $wire['class'] ?? '';

        /**
         * Operation-fingerprint verify FIRST — before any version/allowlist/construct
         * gate. Recompute the canonical body from the RECEIVED wire (minus `fp`) and
         * verify the MAC via the native, over the SAME parsed array that construction
         * uses below (no re-parse between verify and construct — no TOCTOU). A forged,
         * tampered, or replayed-with-different-args wire refuses here and never reaches
         * construction. A body that cannot canonicalize refuses too — never a silent
         * empty canon that would collide onto one MAC.
         */
        $fp = $wire['fp'] ?? null;
        if (!is_string($fp)) {
            return new Refused($class, 'fingerprint_invalid');
        }
        try {
            $canonical = Wire::canonicalBody($wire);
        } catch (\JsonException) {
            return new Refused($class, 'fingerprint_uncanonicalizable');
        }
        $check = new Fingerprint()->verify($canonical, $fp);
        if ($check === FingerprintCheck::SecretUnavailable) {
            return new Refused($class, 'fingerprint_unavailable');
        }
        if ($check !== FingerprintCheck::Valid) {
            return new Refused($class, 'fingerprint_invalid');
        }

        if (($wire['v'] ?? 0) !== Wire::VERSION) {
            return new Refused($class, 'version_skew');
        }
        if (!array_key_exists($class, $this->granted)) {
            return new Refused($class, 'undeclared');
        }
        /**
         * THE capability gate — and it stays STRING-LEVEL by contract. Each GRANTED
         * `Capability` is serialized to its wire token via {@see Wire::capabilityToken}
         * (the mint-side function, so the bytes match); each incoming wire token is then
         * compared as an OPAQUE STRING against that trusted, in-process set.
         *
         * NEVER instantiate a `Capability` FROM a wire token here — no `constant()`, no
         * `ReflectionEnum`, no `Enum::from()`/`::tryFrom()`/`::cases()` driven by the
         * untrusted wire string, anywhere in this decode path. Materializing an enum
         * named by the wire would reopen the class-from-untrusted-input vector the
         * allowlist exists to close; an unknown, forged, or renamed token simply misses
         * `in_array` and refuses (fail-closed). If a real `list<Capability>` is ever
         * needed far-side, rebuild it from the GRANTED (trusted) enums, never the wire.
         *
         * And caps are NEVER stored on the rehydrated object: they are gated here and
         * DISCARDED — nothing downstream has a caps field to populate. That is the
         * structural line to defend: if a future refactor is ever tempted to materialize
         * an enum "for convenience," there must remain nothing on the object to hold it.
         */
        $grantedTokens = array_map(Wire::capabilityToken(...), $this->granted[$class]);
        foreach ($wire['caps'] ?? [] as $wireToken) {
            if (!in_array($wireToken, $grantedTokens, true)) {
                return new Refused($class, 'ungranted');
            }
        }
        if (!class_exists($class)) {
            return new Refused($class, 'missing');
        }
        if (!is_subclass_of($class, Projectable::class)) {
            return new Refused($class, 'not_projectable');
        }

        try {
            return new $class(...($wire['args'] ?? []));
        } catch (\Throwable) {
            return new Refused($class, 'rehydrate_failed');
        }
    }
}
