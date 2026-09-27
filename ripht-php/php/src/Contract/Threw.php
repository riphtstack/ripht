<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * The UNIT BODY threw (app/framework code). The mechanism caught it; the consumer
 * CLASSIFIES it (into its own Fault model). Provenance is raw data for that
 * classifier — did it cross a process boundary, was it a contract violation —
 * not a classified fault.
 */
final readonly class Threw implements Completion
{
    use CompletionMarks;

    /** @param array{crossed_process?: bool, contract_violation?: bool} $provenance */
    public function __construct(
        public string $class,
        public string $message,
        public array $provenance = [],
        public ?string $identity = null,
        public int $startedNs = 0,
        public int $endedNs = 0,
    ) {}
}
