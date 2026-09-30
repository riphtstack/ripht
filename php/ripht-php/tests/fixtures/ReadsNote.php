<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** Reads the crossed Note the app's env merged — proves a named override crossed. */
final readonly class ReadsNote implements Runnable
{
    public function __invoke(Context $context): string
    {
        return AppEnv::of($context)->note?->text ?? 'none';
    }
}
