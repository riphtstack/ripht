<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Runtime\Scheduler;

/** Reports the virtual wall reading of the scheduler the far side runs on. */
final readonly class ReportsWall implements Runnable
{
    public function __invoke(Context $context): int
    {
        return Scheduler::current()->wallNs();
    }
}
