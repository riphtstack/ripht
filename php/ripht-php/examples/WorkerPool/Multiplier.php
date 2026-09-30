<?php

declare(strict_types=1);

namespace Ripht\Examples\WorkerPool;

/** A dependency rebuilt fresh in each child by the app's env (never forked live). */
final class Multiplier
{
    public function __construct(
        private readonly int $factor,
    ) {}

    public function by(int $n): int
    {
        return $n * $this->factor;
    }
}
