<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * The ONE place the `ripht_fingerprint_*` natives are touched (the containment
 * boundary, SURFACE.md § Layering) — the operation-fingerprint sibling of {@see Reactor}
 * and {@see Forking}. It mints a per-message MAC over a canonical wire body and
 * verifies one; the per-install secret and the HMAC primitive live in Rust and never
 * reach PHP.
 *
 * The two methods handle a native refusal DIFFERENTLY, on purpose:
 *
 * - {@see mint} throws {@see ReactorFault} on any refusal (a missing secret). Minting
 *   happens at project-time, where a value that cannot be authenticated must not be
 *   allowed to cross — the same fail-loud posture as {@see \Ripht\Wire}'s wire-safe
 *   check throwing on a bad argument.
 * - {@see verify} NEVER throws. It returns a {@see FingerprintCheck} so the far-side
 *   Registry can turn a bad MAC or a missing secret into a `Refused` VALUE, which is
 *   rehydrate's non-throwing contract.
 *
 * @internal
 */
final class Fingerprint
{
    /**
     * Mint the fingerprint for a canonical body. Throws on refusal (no secret loaded):
     * a wire that cannot be authenticated must not cross.
     */
    public function mint(string $canonicalBody): string
    {
        $result = ripht_fingerprint_mint($canonicalBody);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('fingerprint_mint: ' . ($result['reason'] ?? 'unknown'));
        }

        return $result['fp'];
    }

    /**
     * Verify a fingerprint against a fresh MAC of the canonical body (constant-time,
     * Rust-side). Never throws — the outcome is a value the Registry maps to a refusal.
     */
    public function verify(string $canonicalBody, string $fp): FingerprintCheck
    {
        $result = ripht_fingerprint_verify($canonicalBody, $fp);
        if (($result['ok'] ?? false) === true) {
            return FingerprintCheck::Valid;
        }

        return ($result['reason'] ?? '') === 'secret_unavailable'
            ? FingerprintCheck::SecretUnavailable
            : FingerprintCheck::Invalid;
    }
}
