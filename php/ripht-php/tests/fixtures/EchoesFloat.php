<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** Returns its own float argument, to prove a float field of the work crosses in intact. */
final readonly class EchoesFloat implements Runnable
{
    public function __construct(
        public float $value,
    ) {}

    public function __invoke(Context $context): float
    {
        return $this->value;
    }
}
