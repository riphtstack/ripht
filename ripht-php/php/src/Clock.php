<?php

declare(strict_types=1);

namespace Ripht;

/**
 * Monotonic time in nanoseconds. `hrtime(true)` is already monotonic in-process;
 * a shared cross-process epoch (the reserved `ripht_*` monotonic native) swaps in
 * later without changing this surface. In a deterministic scheduler run, the
 * scheduler's virtual clock is used instead (see Runtime\Scheduler).
 */
final class Clock
{
    public static function nowNs(): int
    {
        return hrtime(true);
    }
}
