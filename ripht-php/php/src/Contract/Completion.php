<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * The raw completion signal — a tagged sum, FOUR variants:
 *   Completed | Cancelled | Threw | HostFault.
 *
 * The mechanism catches; the consumer classifies. `Threw` (unit-body throw) is
 * the consumer's to map into its outcome model; `HostFault` (scheduler/reactor/
 * host failure) is NOT a unit outcome — the consumer routes it to supervision,
 * never into a finish. Every variant carries the Projectable identity (when
 * present) and monotonic start/end marks.
 *
 * Marker interface; match with `instanceof` and read the variant's public props.
 */
interface Completion
{
    public function identity(): ?string;

    public function startedNs(): int;

    public function endedNs(): int;
}
