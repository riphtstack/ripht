<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/**
 * Counts boot-file evaluations in the current process, by fixture name. A boot fixture
 * records itself when it is evaluated, so a stage can prove a file ran exactly once per
 * process, and a far unit can report which boot files its own process evaluated.
 */
final class BootLog
{
    /** @var array<string, int> fixture name => evaluations in this process */
    public static array $evaluations = [];

    public static function record(string $name): void
    {
        self::$evaluations[$name] = (self::$evaluations[$name] ?? 0) + 1;
    }
}
