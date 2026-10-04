<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** Holds on `Context::awaitCancel` in the process it runs in; with `$below` it first crosses again and holds there, with `$deadline` it holds under that deadline. */
final readonly class Holds implements Runnable
{
    public function __construct(
        public bool $below = false,
        public ?float $deadline = null,
    ) {}

    public function __invoke(Context $context): never
    {
        if ($this->below) {
            $context->runProcess(new self());
        }
        ($this->deadline === null ? $context : $context->withDeadline($this->deadline))->awaitCancel();
    }
}
