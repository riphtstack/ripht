<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** Uses the config-derived Multiplier — proves the config snapshot crossed as data. */
final readonly class NeedsMultiplier implements Runnable
{
    public function __construct(
        public int $n,
    ) {}

    public function __invoke(Context $context): int
    {
        return AppEnv::of($context)->multiplier->by($this->n);
    }
}
