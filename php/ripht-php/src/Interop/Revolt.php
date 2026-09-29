<?php

declare(strict_types=1);

namespace Ripht\Interop;

use function Amp\async;

/**
 * OPT-IN interop — NOT the ripht app surface. It lets a ripht process call an
 * existing Amp / React (Revolt) library: `Revolt::run($fn)` runs `$fn` as an Amp
 * coroutine on Revolt's event loop and returns its result, so `$fn` may use
 * `Amp\delay`, an Amp HTTP client, or any Revolt-based library.
 *
 * SCOPE (honest): this runs Amp on its OWN (Revolt default) event loop within the
 * process — it does NOT unify that loop with the ripht reactor. Making a foreign
 * Amp socket poll ON the ripht reactor needs a `ripht_fd_register(existing_fd)`
 * native (a reserved contract extension), so the two schedulers do not yet advance
 * together. Use ripht's own primitives for ripht-native concurrency; reach for this
 * only to consume an existing Amp/React library. Requires `amphp/amp`.
 */
final class Revolt
{
    /**
     * Run `$main` as an Amp coroutine on the Revolt loop and return its result.
     *
     * @param \Closure(): mixed $main
     */
    public static function run(\Closure $main): mixed
    {
        return async($main)->await();
    }
}
