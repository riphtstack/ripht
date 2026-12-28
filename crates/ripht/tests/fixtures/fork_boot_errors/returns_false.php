<?php

declare(strict_types=1);

namespace TestChild;

/** A fork-child entry that only proves it ran, by its exit status. */
final class Entry
{
    public static function main(): int
    {
        return 93;
    }
}

// An autoload file's return value is not part of the boot contract.
return false;
