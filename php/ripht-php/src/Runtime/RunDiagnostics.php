<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * A snapshot of the whole run, read through {@see Scheduler::diagnostics}: the subtree readings
 * of the run's root context, and the event-loop facts no unit owns, because one wait or poll
 * serves every parked fiber at once. For tests and diagnostics, not a metrics API.
 */
final readonly class RunDiagnostics
{
    /**
     * @param int $liveBindings fiber-local records held by every fiber in the run whose body has
     *        not ended, bound or not
     * @param int $wakes the root context's `wakes` reading: every resume from a park by a fiber
     *        bound under it; a fiber's start is not a wake
     * @param int $waits turns the loop waited because nothing was ready: each went to the
     *        reactor, slept, or jumped the virtual clock. A hold adds the turn it blocks in and
     *        one per event that ends it, never one per interval
     * @param int $unboundedPolls reactor polls with no timeout, blocking until an event
     * @param int $boundedPolls reactor polls with a timeout, a zero timeout included
     * @param int $longestPollBoundNs the longest poll timeout, in nanoseconds
     */
    public function __construct(
        public int $liveBindings,
        public int $wakes,
        public int $waits,
        public int $unboundedPolls,
        public int $boundedPolls,
        public int $longestPollBoundNs,
    ) {}
}
