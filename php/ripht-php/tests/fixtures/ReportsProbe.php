<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** Reports what the far side of a crossing sees for the `PROBE` fiber-local key. */
final readonly class ReportsProbe implements Runnable
{
    /** @return array{bound: bool, found: mixed} */
    public function __invoke(Context $context): array
    {
        return ['bound' => PROBE->bound(), 'found' => PROBE->find()];
    }
}
