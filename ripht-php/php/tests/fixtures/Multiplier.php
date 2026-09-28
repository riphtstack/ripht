<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/** A dependency whose factor comes from the config snapshot — proves config crosses as data. */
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
