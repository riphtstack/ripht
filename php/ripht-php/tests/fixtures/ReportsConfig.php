<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Boot;
use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** Reports the config slice of the `Boot` the far app's env carries. */
final readonly class ReportsConfig implements Runnable
{
    /** @return array<string, mixed> */
    public function __invoke(Context $context): array
    {
        $carried = $context->carried();

        return $carried instanceof Boot ? $carried->config : throw MissingEnv::notEstablished();
    }
}
