<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** Reports what the far side of a crossing sees for the `Probe` fiber-local value. */
final readonly class ReportsProbe implements Runnable
{
    /** @return array{bound: bool, found: mixed} */
    public function __invoke(Context $context): array
    {
        $probe = Probe::current();

        return ['bound' => $probe !== null, 'found' => $probe?->label];
    }
}
