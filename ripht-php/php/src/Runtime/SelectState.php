<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * The shared state of one `select` across N channels. The select-waiter fiber is
 * registered in every channel's receiver queue; the first channel to deliver (or
 * close) CLAIMS it — a one-shot guard so a same-tick second delivery can't satisfy
 * it twice — and detaches it from all the others. On cancel/deadlock the scheduler
 * runs the same detach through `detachAll`.
 */
final class SelectState
{
    public bool $claimed = false;

    /** @param list<Channel<mixed>> $channels */
    public function __construct(
        private readonly array $channels,
    ) {}

    /** Claim this select once; returns false if another channel already won. */
    public function claim(): bool
    {
        if ($this->claimed) {
            return false;
        }
        $this->claimed = true;

        return true;
    }

    /** Remove this select's waiter entry from every channel it registered on. */
    public function detachAll(): void
    {
        foreach ($this->channels as $channel) {
            $channel->detachSelect($this);
        }
    }
}
