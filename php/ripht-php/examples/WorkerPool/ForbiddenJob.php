<?php

declare(strict_types=1);

namespace Ripht\Examples\WorkerPool;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** A job the comproot's Registry does NOT declare — must be Refused child-side, never run. */
final readonly class ForbiddenJob implements Runnable
{
    public function __invoke(Context $context): string
    {
        return 'should-never-run';
    }
}
