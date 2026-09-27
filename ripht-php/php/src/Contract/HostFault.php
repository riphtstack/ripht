<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * The SCHEDULER/REACTOR/HOST itself failed (poller error, fd exhaustion, native
 * panic, OOM, a wire drop mid-projection). This is NOT a unit outcome — the
 * consumer routes it to supervision/shutdown, never classifies it as a unit's
 * fault into a finish. Kept distinct from `Threw` on purpose (mechanism vs policy).
 */
final readonly class HostFault implements Completion
{
    use CompletionMarks;

    public function __construct(
        public string $reason,
        public ?string $identity = null,
        public int $startedNs = 0,
        public int $endedNs = 0,
    ) {}
}
