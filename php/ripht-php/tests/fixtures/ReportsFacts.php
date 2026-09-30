<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/**
 * Returns the fields of the exact `Boot` the far app's env received, so a crossing's facts
 * can be compared field-for-field against the root-boot facts — the determinism guardrail.
 * A `Boot` is not wire-safe, so it crosses as its field array and the caller rebuilds it.
 */
final readonly class ReportsFacts implements Runnable
{
    /** @return array<string, mixed> */
    public function __invoke(Context $context): array
    {
        return get_object_vars(ConfigEnv::of($context)->facts);
    }
}
