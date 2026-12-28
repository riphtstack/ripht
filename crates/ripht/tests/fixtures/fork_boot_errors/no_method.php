<?php

declare(strict_types=1);

namespace TestChild;

/** Declares the entry's method, but not as a static one. */
final class Entry
{
    public function main(): int
    {
        return 93;
    }
}
