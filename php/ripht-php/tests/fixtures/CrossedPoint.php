<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Wire;

final readonly class CrossedPoint implements Runnable
{
    public function __construct(
        public int $x,
        public int $y,
    ) {}

    /** @return array{id: string, sum: int, pid: int} */
    public function __invoke(Context $context): array
    {
        return [
            'id' => Wire::project($this)['id'],
            'sum' => $this->x + $this->y,
            'pid' => getmypid() ?: 0,
        ];
    }
}
