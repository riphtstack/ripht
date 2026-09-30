<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/** An idle notification that cannot be installed: a bad threshold, or a scheduler that already has one. */
final class IdleRefused extends \LogicException
{
    public static function threshold(float $seconds): self
    {
        return new self(sprintf('an idle threshold must be a positive, finite duration of at least 1 ns; got %s s', var_export($seconds, true)));
    }

    public static function thresholdNs(int $afterNs): self
    {
        return new self("an idle threshold must be at least 1 ns; got {$afterNs} ns");
    }

    public static function alreadyInstalled(): self
    {
        return new self('an idle notification is already installed on this scheduler');
    }
}
