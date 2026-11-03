<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Console\Contract\Inbound;
use Ripht\Console\Contract\TerminalEvent;

/** One terminal event read by the handler, in arrival order. */
final readonly class EventFrame implements Inbound
{
    public function __construct(
        public TerminalEvent $event,
    ) {
    }
}
