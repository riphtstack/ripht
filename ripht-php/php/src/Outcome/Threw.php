<?php

declare(strict_types=1);

namespace Ripht\Outcome;

use Ripht\Contract\Completion;

/**
 * The UNIT BODY threw (app/framework code). The mechanism caught it; the consumer
 * CLASSIFIES it (into its own Fault model). Provenance is raw data for that
 * classifier — did it cross a process boundary, was it a contract violation —
 * not a classified fault.
 *
 * Not a `readonly class` — the derived `CompletionMarks` hooks are virtual
 * properties and PHP forbids hooks on readonly; each stored property stays
 * `readonly` on its own.
 */
final class Threw implements Completion
{
    use CompletionMarks;

    public CompletionStatus $status { get => CompletionStatus::Threw; }

    /** @param array{crossed_process?: bool, contract_violation?: bool} $provenance */
    public function __construct(
        public readonly string $class,
        public readonly string $message,
        public readonly array $provenance = [],
        public readonly ?string $identity = null,
        public readonly int $startedNs = 0,
        public readonly int $endedNs = 0,
    ) {}

    public function err(): string
    {
        return $this->class . ': ' . $this->message;
    }
}
