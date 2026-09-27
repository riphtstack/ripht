<?php

declare(strict_types=1);

namespace Ripht\Contract;

/** Success (T): the unit returned a value. Unmarked at the value level; the consumer decides what T means. */
final readonly class Completed implements Completion
{
    use CompletionMarks;

    public function __construct(
        public mixed $value,
        public ?string $identity = null,
        public int $startedNs = 0,
        public int $endedNs = 0,
    ) {}
}
