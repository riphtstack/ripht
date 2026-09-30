<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/** A pure far dependency, rebuilt fresh in the child by the app's env closure (never forked live). */
final class Doubler
{
    public function of(int $n): int
    {
        return $n * 2;
    }
}
