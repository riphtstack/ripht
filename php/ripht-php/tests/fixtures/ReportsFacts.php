<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Boot;
use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/**
 * Returns the exact `Boot` the far app's env received, so a crossing's facts can
 * be compared field-for-field against the root-boot facts — the determinism guardrail.
 * The `Boot` crosses back as its public fields, so the caller rebuilds it.
 */
final readonly class ReportsFacts implements Runnable
{
    public function __invoke(Context $context): Boot
    {
        return ConfigEnv::of($context)->facts;
    }
}
