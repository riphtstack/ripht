<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Console\Contract\Inbound;

/**
 * A body this side could not decode. `$reason` names fields only, never a value from the frame, the
 * same discipline as {@see \Ripht\Console\Native\ConsoleFault::badFrame()}.
 */
final readonly class BadFrame implements Inbound
{
    public function __construct(
        public string $reason,
    ) {
    }
}
