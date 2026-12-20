<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/** A fork-child entry that only proves it ran, by its exit status. */
final class ForkChild
{
    public static function main(): int
    {
        return 93;
    }
}

// An autoload file's return value is not part of the boot contract.
return false;
