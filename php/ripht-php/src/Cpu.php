<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Runtime\Scheduler;

/**
 * Burns CPU off the carrier thread. `Cpu::burn($iterations)` runs `$iterations` passes of a
 * built-in Rust busy loop on a helper thread and PARKS the fiber until the loop ends — the
 * scheduler keeps serving other fibers and timers meanwhile. It computes nothing and returns
 * nothing: it is a known amount of real CPU load that never stalls the runtime, for tests,
 * examples and load probes. Straight-line, no await.
 *
 * No PHP runs on the helper thread. The engine is non-ZTS, so a PHP closure cannot execute off
 * the carrier. Real Rust work is a named job through {@see Offload::call}; off-carrier PHP work
 * is `Context::runProcess` (process isolation).
 */
final class Cpu
{
    public static function burn(int $iterations): void
    {
        $scheduler = Scheduler::current();
        $handle = $scheduler->offload($iterations);
        try {
            $scheduler->parkOnReadable($handle);
            /** Drain the completion byte. */
            $scheduler->fdRead($handle, 1);
        } finally {
            /**
             * On a deadline/cancel the park throws before the byte is drained; the
             * detached offload thread finishes and closes its own write end
             * harmlessly, but the read handle is ours to release either way.
             */
            $scheduler->closeHandle($handle);
        }
    }
}
