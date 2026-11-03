<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/** A clock duration or absolute deadline that cannot be represented safely. */
final class ClockRefused extends \LogicException
{
    public static function duration(string $operation, float $seconds): self
    {
        return new self(sprintf('%s needs a finite duration representable as integer nanoseconds; got %s s', $operation, var_export($seconds, true)));
    }

    public static function nanoseconds(string $operation, int $nanoseconds): self
    {
        return new self(sprintf('%s needs a non-negative integer duration; got %d ns', $operation, $nanoseconds));
    }

    public static function deadlineOverflow(string $operation, int $nowNs, int $delayNs): self
    {
        return new self(sprintf('%s would exceed %d ns: %d ns now plus a %d ns delay', $operation, PHP_INT_MAX, $nowNs, $delayNs));
    }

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
