<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Console\Contract\Inbound;

/** The handler ended the session; `$refusal` says why. */
final readonly class RefusedFrame implements Inbound
{
    public function __construct(
        public Refusal $refusal,
    ) {
    }
}
