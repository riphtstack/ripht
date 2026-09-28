<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** A throwing Runnable — proves a far-side throw crosses back as Threw(crossed_process). */
final readonly class Boom implements Runnable
{
    public function __construct(
        public string $note = 'boom',
    ) {}

    public function __invoke(Context $context): mixed
    {
        throw new \RuntimeException($this->note);
    }
}
