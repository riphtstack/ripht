<?php

declare(strict_types=1);

namespace Ripht;

/**
 * Monotonic time in nanoseconds. `hrtime(true)` is already monotonic in-process;
 * a shared cross-process epoch (the reserved `ripht_*` monotonic native) swaps in
 * later without changing this surface. In a deterministic scheduler run, the
 * scheduler's virtual clock is used instead (see Runtime\Scheduler). `now`,
 * `elapsedNs`, and `elapsed` are the readings a caller needs without hand-scaling
 * `nowNs()` at every call site.
 */
final class Clock
{
    private const float NANOS_PER_SECOND = 1_000_000_000.0;

    public static function nowNs(): int
    {
        return hrtime(true);
    }

    /** Monotonic now in seconds — `nowNs()` scaled to a float. */
    public static function now(): float
    {
        return self::nowNs() / self::NANOS_PER_SECOND;
    }

    /** Nanoseconds elapsed since a prior `nowNs()` reading. */
    public static function elapsedNs(int $sinceNs): int
    {
        return self::nowNs() - $sinceNs;
    }

    /** Seconds elapsed since a prior `nowNs()` reading. */
    public static function elapsed(int $sinceNs): float
    {
        return self::elapsedNs($sinceNs) / self::NANOS_PER_SECOND;
    }
}
