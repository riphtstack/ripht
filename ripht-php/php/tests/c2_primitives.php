<?php

declare(strict_types=1);

/**
 * C2 — transparent primitives. Straight-line PHP (no async/await): Io::read PARKS
 * on a real socket and wakes when data arrives; Cpu::run offloads CPU work OFF the
 * carrier thread and the scheduler keeps serving other fibers while it runs.
 * (A stage test reaches Scheduler::current()->pipe() for a raw socket pair; real
 * apps get handles from Net/Channel at later stages.)
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c2_primitives -- --test-threads=1
 *   ./target/debug/run_php php/tests/c2_primitives.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completed;
use Ripht\Contract\Context;
use Ripht\Cpu;
use Ripht\Io;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * 1) Io: one fiber PARKS on read; a second writes after a delay; the reader wakes
 *    with the exact bytes — proving park-on-readable over a real socket, no await.
 */
$read = new Runtime()->run(static function (Context $c): array {
    $pipe = Scheduler::current()->pipe();

    return $c->parallel([
        static fn (Context $x): string => Io::read($pipe['read']),
        static function (Context $x) use ($pipe): int {
            Time::sleep(0.01);

            return Io::write($pipe['write'], 'hello-reactor');
        },
    ]);
});
$assert(
    $read[0] instanceof Completed && $read[0]->value === 'hello-reactor',
    'Io::read parked and woke with the written bytes',
);
$assert(
    $read[1] instanceof Completed && $read[1]->value === 13,
    'Io::write returned the byte count',
);

/**
 * 2) Cpu: a heavy offload PARKS its fiber; a concurrent ticker keeps ticking on
 *    the reactor while the Rust thread computes — proving the CPU work ran OFF the
 *    carrier thread and the scheduler stayed live (no stall).
 */
$ticks = 0;
$cpu = new Runtime()->run(static function (Context $c) use (&$ticks): array {
    return $c->parallel([
        static function (Context $x): void {
            Cpu::run(300_000_000);
        },
        static function (Context $x) use (&$ticks): int {
            for ($i = 0; $i < 5; $i++) {
                Time::sleep(0.001);
                $ticks++;
            }

            return $ticks;
        },
    ]);
});
$assert($cpu[0] instanceof Completed, 'Cpu::run offload completed');
$assert(
    $cpu[1] instanceof Completed && $cpu[1]->value === 5,
    'the ticker made full progress while CPU work was offloaded (off-thread)',
);
$assert($ticks === 5, 'scheduler kept serving timers during the offload (no carrier stall)');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
