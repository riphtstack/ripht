<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Outcome\Completed;
use Ripht\Outcome\Refused;

/** Reports its own process, then crosses again into `$app` and reports the grandchild's. */
final readonly class CrossesInto implements Runnable
{
    public function __construct(
        public string $app,
    ) {}

    /** @return array{self: array<string, mixed>, inner: mixed} */
    public function __invoke(Context $context): array
    {
        $self = new ReportsChild()($context);
        $inner = $context->runProcess(new ReportsChild(), app: $this->app);

        return [
            'self' => $self,
            'inner' => match (true) {
                $inner instanceof Completed => $inner->value,
                $inner instanceof Refused => "Refused:{$inner->reason}",
                default => $inner::class . ':' . ($inner->reason ?? ''),
            },
        ];
    }
}
