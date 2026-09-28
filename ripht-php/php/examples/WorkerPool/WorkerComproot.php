<?php

declare(strict_types=1);

namespace Ripht\Examples\WorkerPool;

use Ripht\Contract\Comproot;
use Ripht\Contract\RegistryProvider;
use Ripht\Fork\ReproducingFacts;
use Ripht\Registry;

/**
 * The worker app's composition root, re-located and re-run in every child: a PURE
 * function of `(ReproducingFacts, crossed)` that builds the base WorkerEnv from the
 * passed config snapshot, and provides the far allowlist (its Registry) the child
 * rebuilds to gate rehydration.
 */
final class WorkerComproot implements Comproot, RegistryProvider
{
    public function __invoke(ReproducingFacts $facts, mixed $crossed = null): mixed
    {
        $factor = $facts->config['factor'] ?? 10;

        return new WorkerEnv(new Multiplier(is_int($factor) ? $factor : 10));
    }

    public function registry(): Registry
    {
        $registry = new Registry();
        $registry->declare(ScaleJob::class);
        /** ForbiddenJob intentionally NOT declared. */

        return $registry;
    }
}
