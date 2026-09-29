<?php

declare(strict_types=1);

namespace Ripht\Outcome;

use Ripht\Contract\Completion;

/**
 * Success (T): the unit returned a value. Unmarked at the value level; the consumer decides what T means.
 *
 * Not a `readonly class`: the derived hooks in `CompletionMarks` are virtual
 * properties, and PHP forbids hooks on readonly properties — so immutability
 * lives on each stored `readonly` promoted property instead.
 */
final class Completed implements Completion
{
    use CompletionMarks;

    public CompletionStatus $status { get => CompletionStatus::Completed; }

    public function __construct(
        public readonly mixed $value,
        public readonly ?string $identity = null,
        public readonly int $startedNs = 0,
        public readonly int $endedNs = 0,
    ) {}

    public function err(): string
    {
        throw new \LogicException(
            'Completion::err() called on a Completed completion; check $failed or use errOr()',
        );
    }
}
