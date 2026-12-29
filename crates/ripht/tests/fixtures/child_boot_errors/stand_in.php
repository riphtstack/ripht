<?php

declare(strict_types=1);

namespace TestChild;

/** A PHP child entry that only proves it ran, by its exit status. */
final class Entry
{
    public static function main(): int
    {
        return 93;
    }
}
