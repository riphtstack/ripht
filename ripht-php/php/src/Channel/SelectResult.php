<?php

declare(strict_types=1);

namespace Ripht\Channel;

use Ripht\Contract\Channel;

/**
 * The outcome of `Context::select()` — which channel became ready and the value
 * received from it. `$closed` is true when the ready channel was closed+drained
 * (the receive would otherwise throw `ChannelClosed`), so a select loop can drop
 * that channel rather than catch.
 */
final readonly class SelectResult
{
    /** @param Channel<mixed> $channel */
    public function __construct(
        public Channel $channel,
        public mixed $value,
        public bool $closed = false,
    ) {}
}
