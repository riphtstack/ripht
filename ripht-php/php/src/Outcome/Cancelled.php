<?php

declare(strict_types=1);

namespace Ripht\Outcome;

use Ripht\Contract\Completion;

/**
 * The supervisor stopped the unit (deadline/cancel). A value, never a throw.
 *
 * Not a `readonly class` — the derived `CompletionMarks` hooks are virtual
 * properties and PHP forbids hooks on readonly; each stored property stays
 * `readonly` on its own.
 */
final class Cancelled implements Completion
{
    use CompletionMarks;

    public CompletionStatus $status { get => CompletionStatus::Cancelled; }

    public function __construct(
        public readonly CancelCause $cause,
        public readonly ?string $detail = null,
        public readonly ?string $identity = null,
        public readonly int $startedNs = 0,
        public readonly int $endedNs = 0,
    ) {}

    public function err(): string
    {
        return 'cancelled: ' . $this->cause->name
            . ($this->detail !== null ? ' (' . $this->detail . ')' : '');
    }
}
