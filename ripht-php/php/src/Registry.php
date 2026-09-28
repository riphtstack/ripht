<?php

declare(strict_types=1);

namespace Ripht;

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
    /** @var array<class-string, list<string>> declared class => the capabilities it is granted */
    private array $granted = [];

    /**
     * Allow `$class` to be rehydrated here, granting it `$grantedCaps`. (`declare`
     * is the ratified name; PHP 8 accepts a keyword as a method name.)
     *
     * @param class-string $class
     * @param list<string>  $grantedCaps
     */
    public function declare(string $class, array $grantedCaps = []): void
    {
        $this->granted[$class] = $grantedCaps;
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
        foreach ($wire['caps'] ?? [] as $capability) {
            if (!in_array($capability, $this->granted[$class], true)) {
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
