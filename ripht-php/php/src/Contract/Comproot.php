<?php

declare(strict_types=1);

namespace Ripht\Contract;

use Ripht\Fork\ReproducingFacts;

/**
 * The app's single composition root, as a RE-LOCATABLE declared class — the one
 * seam that builds the base capability environment a work runs under. It must be a
 * named, autoloadable class (a fork child re-execs a fresh runtime with no parent
 * heap and instantiates it by class-string via the app autoloader), so it can NEVER
 * be a captured closure. One per app: every forked child re-runs it, which is why
 * it must be PURE and DETERMINISTIC — same `ReproducingFacts` in, same base `Env`
 * out, no side effects, no reading of process identity (its signature only receives
 * the reproducing tier, so identity is structurally out of reach).
 *
 * `$crossed` carries the overrides the fork call NAMED to cross (already rehydrated
 * from their projected form, Registry-gated) — the comproot is the one typeless-to-
 * core place that merges them onto the base to produce the far `Env`. It is `null`
 * for a bare fork (or in-process root construction), yielding pure base. The return
 * is the carried `Env` value (opaque `mixed` to the mechanism; the consumer types
 * it).
 */
interface Comproot
{
    public function __invoke(ReproducingFacts $facts, mixed $crossed = null): mixed;
}
