<?php

declare(strict_types=1);

namespace Ripht\Examples\WorkerPool;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** A job that binds its dependency from the far WorkerEnv — pure, wire-safe ctor args. */
final readonly class ScaleJob implements Runnable
{
    public function __construct(
        public int $value,
    ) {}

    public function __invoke(Context $context): int
    {
        return WorkerEnv::of($context)->multiplier->by($this->value);
    }
}
