<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Time;

/** Sleeps in its OWN child runtime before returning — proves the child has a real scheduler. */
final readonly class SlowAdder implements Runnable
{
    public function __construct(
        public int $a,
        public int $b,
    ) {}

    public function __invoke(Context $context): int
    {
        Time::sleep(0.03);

        return $this->a + $this->b;
    }
}
