<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** Reports the boot files the far process evaluated, and that process's pid. */
final readonly class ReportsBootLog implements Runnable
{
    /** @return array{pid: int, evaluations: array<string, int>} */
    public function __invoke(Context $context): array
    {
        return ['pid' => getmypid() ?: 0, 'evaluations' => BootLog::$evaluations];
    }
}
