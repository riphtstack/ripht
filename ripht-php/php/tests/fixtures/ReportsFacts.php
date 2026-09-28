<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Fork\ReproducingFacts;

/**
 * Returns the exact `ReproducingFacts` the far comproot built, so a crossing's facts can
 * be compared field-for-field against the root-boot facts — the C1 determinism guardrail.
 */
final readonly class ReportsFacts implements Runnable
{
    public function __invoke(Context $context): ReproducingFacts
    {
        return ConfigEnv::of($context)->facts;
    }
}
