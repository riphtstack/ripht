<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Runtime\Scheduler;

/**
 * Transparent CPU offload. `Cpu::run($workUnits)` moves a block of CPU work OFF
 * the carrier thread onto a Rust worker and PARKS the fiber until it finishes —
 * the scheduler keeps serving other fibers/timers meanwhile, so a heavy
 * computation no longer stalls the runtime. Straight-line, no await.
 *
 * It takes work-UNITS (Rust-side work), never a PHP closure. The engine is non-ZTS
 * — a PHP closure cannot execute off the carrier, so accepting one and running it
 * inline would silently violate the "off the carrier" contract (it would freeze
 * every fiber). Off-carrier PHP execution has an honest home: `Context::runProcess`
 * (process isolation, C5.5). Cpu = off-carrier Rust work; runProcess = off-carrier
 * PHP work; neither ever silently runs on the carrier.
 */
final class Cpu
{
    public static function run(int $workUnits): void
    {
        $scheduler = Scheduler::current();
        $handle = $scheduler->offload($workUnits);
        $scheduler->parkOnReadable($handle);
        $scheduler->fdRead($handle, 1); // drain the completion byte
        $scheduler->closeHandle($handle);
    }
}
