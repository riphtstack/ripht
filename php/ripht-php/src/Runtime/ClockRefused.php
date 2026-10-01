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
}
