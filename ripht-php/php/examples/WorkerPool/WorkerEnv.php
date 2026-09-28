<?php

declare(strict_types=1);

namespace Ripht\Examples\WorkerPool;

use Ripht\Contract\Context;

/**
 * The consumer-owned environment carried on the far scope: an opaque `mixed` to core,
 * a typed shape here. `of()` binds it from the scope's carried value at the dispatch
 * boundary, failing loudly when the comproot never established one.
 */
final readonly class WorkerEnv
{
    public function __construct(
        public Multiplier $multiplier,
    ) {}

    public static function of(Context $context): self
    {
        $carried = $context->carried();

        return $carried instanceof self
            ? $carried
            : throw new \LogicException('the WorkerEnv was not established on this scope');
    }
}
