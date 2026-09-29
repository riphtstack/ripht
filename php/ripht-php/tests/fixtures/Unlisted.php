<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** A Runnable the comproot's Registry does NOT declare — must be Refused child-side, never run. */
final readonly class Unlisted implements Runnable
{
    public function __construct(
        public string $marker = 'x',
    ) {}

    public function __invoke(Context $context): string
    {
        return 'should-never-run';
    }
}
