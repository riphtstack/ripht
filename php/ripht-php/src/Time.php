<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Runtime\Scheduler;

/**
 * Transparent timer: `Time::sleep()` PARKS the running fiber on the ambient
 * scheduler and returns when due — no await. Other fibers run meanwhile. In a
 * deterministic run the scheduler advances virtual time to the next timer, so
 * sleeps are reproducible.
 */
final class Time
{
    public static function sleep(float $seconds): void
    {
        Scheduler::current()->parkOnTimer((int) ($seconds * 1_000_000_000));
    }
}
