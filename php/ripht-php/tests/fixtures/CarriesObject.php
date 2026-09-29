<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/**
 * A Runnable whose constructor argument is an object, so projecting it throws
 * before any crossing starts — the parent-side slot defect a `parallelProcess`
 * batch settles as `Threw`.
 */
final readonly class CarriesObject implements Runnable
{
    public function __construct(
        public object $payload,
    ) {}

    public function __invoke(Context $context): null
    {
        return null;
    }
}
