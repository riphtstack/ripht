<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Outcome\Completed;

/** Crosses again from the process it runs in: proves a child declares the app it was booted from. */
final readonly class CrossesAgain implements Runnable
{
    /** @return array{pid: int, inner: mixed} */
    public function __invoke(Context $context): array
    {
        $inner = $context->runProcess(new Adder(1, 2));

        return ['pid' => getmypid() ?: 0, 'inner' => $inner instanceof Completed ? $inner->value : $inner::class . ':' . ($inner->reason ?? '')];
    }
}
