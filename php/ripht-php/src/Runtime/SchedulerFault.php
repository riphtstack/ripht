<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * A scheduler-level failure delivered INTO a parked fiber as an event, with one of two
 * reasons. `deadlock`: every remaining fiber is blocked on a channel with nothing that
 * can ever wake it (no ready fiber, no timer, no fd, no deadline). `hold_unwakeable`: a
 * fiber holds on `Context::awaitCancel` and nothing can cancel it (no live signal watch
 * on the real clock, no timer, no deadline). The scheduler resumes each such fiber with
 * this; `parkBlocked` and `parkHold` re-throw it, and `runFramed` maps it to a
 * `HostFault` (infrastructure failure — routed to supervision, never a unit-body
 * `Threw`). Distinct from `CancelSignal` (a supervised cancel).
 */
final class SchedulerFault extends \RuntimeException
{
    public function __construct(
        public readonly string $reason,
    ) {
        parent::__construct('ripht: scheduler fault (' . $reason . ')');
    }
}
