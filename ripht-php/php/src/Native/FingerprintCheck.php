<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * The result of an operation-fingerprint verify. It is a VALUE rather than a thrown
 * exception so the far-side {@see \Ripht\Registry::rehydrate} can map a bad or
 * unauthenticated wire to a `Refused` value — rehydrate never throws on a refusal.
 *
 * @internal
 */
enum FingerprintCheck
{
    /** A fresh MAC of the body matched the wire's `fp` under the loaded secret. */
    case Valid;

    /** The `fp` did not match (forged, tampered, or replayed with different args). */
    case Invalid;

    /** No per-install secret is loaded — the fail-closed state (verify refuses). */
    case SecretUnavailable;
}
