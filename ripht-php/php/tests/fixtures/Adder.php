<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** A returning Runnable — proves a value comes back as Completed, from a different process. */
final readonly class Adder implements Runnable
{
    public function __construct(
        public int $a,
        public int $b,
    ) {}

    /** @return array{sum: int, pid: int} */
    public function __invoke(Context $context): array
    {
        return ['sum' => $this->a + $this->b, 'pid' => getmypid() ?: 0];
    }
}
