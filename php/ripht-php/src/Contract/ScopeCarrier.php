<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * An optional intent marker on a carried `Env` value, declaring whether it is meant
 * to cross a `runProcess` fork. It documents intent and lets the mechanism check
 * `crossesFork()` via `instanceof` without ever typing the opaque payload.
 *
 * The marker is NOT the gate. Nothing crosses a fork implicitly — only the overrides
 * a fork call NAMES in its `$cross` list cross, and each of those is gated by being
 * a `Projectable` on the Registry allowlist (the same RCE-safe check a `Runnable`
 * crosses under). A value NAMED to cross that is not `Projectable` + allowlisted is
 * a hard `Refused`; a value whose `crossesFork()` returns `true` but which is not
 * `Projectable` is a consumer error, refused with a clear message. `false` (or not
 * implementing this at all) simply records that the value is process-local.
 */
interface ScopeCarrier
{
    public function crossesFork(): bool;
}
