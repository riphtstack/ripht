<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** Binds a dependency from the far Env the comproot built — proves the comproot ran far-side. */
final readonly class NeedsDoubler implements Runnable
{
    public function __construct(
        public int $n,
    ) {}

    public function __invoke(Context $context): int
    {
        return AppEnv::of($context)->doubler->of($this->n);
    }
}
