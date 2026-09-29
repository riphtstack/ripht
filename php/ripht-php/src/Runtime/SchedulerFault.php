<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * A scheduler-level failure delivered INTO a parked fiber as an event — today only
 * `deadlock`: every remaining fiber is blocked on a channel with nothing that can
 * ever wake it (no ready fiber, no timer, no fd, no deadline). The scheduler
 * resumes each blocked fiber with this; `parkBlocked` re-throws it, and `runFramed`
 * maps it to a `HostFault` (infrastructure failure — routed to supervision, never a
 * unit-body `Threw`). Distinct from `CancelSignal` (a supervised cancel).
 */
final class SchedulerFault extends \RuntimeException
{
    public function __construct(
        public readonly string $reason,
    ) {
        parent::__construct('ripht: scheduler fault (' . $reason . ')');
    }
}
