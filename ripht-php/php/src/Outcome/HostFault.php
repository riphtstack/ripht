<?php

declare(strict_types=1);

namespace Ripht\Outcome;

use Ripht\Contract\Completion;

/**
 * The SCHEDULER/REACTOR/HOST itself failed (poller error, fd exhaustion, native
 * panic, OOM, a wire drop mid-projection). This is NOT a unit outcome — the
 * consumer routes it to supervision/shutdown, never classifies it as a unit's
 * fault into a finish. Kept distinct from `Threw` on purpose (mechanism vs policy).
 *
 * Not a `readonly class` — the derived `CompletionMarks` hooks are virtual
 * properties and PHP forbids hooks on readonly; each stored property stays
 * `readonly` on its own.
 */
final class HostFault implements Completion
{
    use CompletionMarks;

    public CompletionStatus $status { get => CompletionStatus::HostFault; }

    public function __construct(
        public readonly string $reason,
        public readonly ?string $identity = null,
        public readonly int $startedNs = 0,
        public readonly int $endedNs = 0,
    ) {}

    public function err(): string
    {
        return 'host fault: ' . $this->reason;
    }
}
