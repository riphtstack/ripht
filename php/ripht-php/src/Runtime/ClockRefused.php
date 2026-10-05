<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/** A deterministic clock setting that cannot be used. */
final class ClockRefused extends \LogicException
{
    public static function heldLimit(float $seconds): self
    {
        return new self(sprintf('a held-clock limit must be a positive, finite duration of at least 1 ns; got %s s', var_export($seconds, true)));
    }

    public static function grace(float $seconds): self
    {
        return new self(sprintf('a shield\'s grace must be a positive, finite duration of at least 1 ns; got %s s', var_export($seconds, true)));
    }

    public static function wallFrom(int $nanoseconds): self
    {
        return new self(sprintf('a virtual wall epoch must not be negative; got %d ns', $nanoseconds));
    }

    public static function realWall(): self
    {
        return new self('the virtual wall clock exists only on a deterministic scheduler; a real scheduler\'s wall clock is the system\'s');
    }

    public static function wallOverflow(int $virtualNs, int $wallFromNs): self
    {
        return new self(sprintf('the virtual wall clock would exceed %d ns: %d ns of virtual time plus a %d ns epoch', PHP_INT_MAX, $virtualNs, $wallFromNs));
    }
}
