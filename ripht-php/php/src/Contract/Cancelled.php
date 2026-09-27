<?php

declare(strict_types=1);

namespace Ripht\Contract;

/** The supervisor stopped the unit (deadline/cancel). A value, never a throw. */
final readonly class Cancelled implements Completion
{
    use CompletionMarks;

    public function __construct(
        public CancelCause $cause,
        public ?string $detail = null,
        public ?string $identity = null,
        public int $startedNs = 0,
        public int $endedNs = 0,
    ) {}
}
