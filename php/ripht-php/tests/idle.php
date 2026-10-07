<?php

declare(strict_types=1);

/**
 * The scheduler idle notification: `Runtime(idle: Idle::after($seconds, $callback))` runs
 * the callback on the loop once per idle period that lasts at least `$seconds`. Under the
 * deterministic runtime virtual time jumps to the idle due point, so the callback reads
 * `now()` exactly there. Short sleeps never reach the threshold, a `$main` that returns at
 * once never waits for it, a deadlock settles without it, and the real clock fires it
 * during a pure fd wait and before a longer timer. A throwing or parking callback lands in
 * `faults()` and the next period still fires. Destructors of cycles collected from the callback run inline.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/idle.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Cpu;
use Ripht\Outcome\HostFault;
use Ripht\Runtime\Idle;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};
$results = [];

/** A deterministic 1 s sleep with a 0.1 s threshold fires once, at virtual 100 ms. */
$fired = [];
$runtime = new Runtime(deterministic: true, idle: Idle::after(0.1, static function () use (&$fired): void {
    $fired[] = Scheduler::current()->now();
}));
$end = $runtime->run(static function (): int {
    Time::sleep(1.0);

    return Scheduler::current()->now();
});
$results['deterministic_once'] = ['fired' => $fired, 'end' => $end];
$assert($fired === [100_000_000], 'deterministic: one 1 s sleep fires once at now() = 100_000_000');
$assert($end === 1_000_000_000, 'deterministic: the sleep still wakes at 1 s');

/** Two idle periods separated by work fire twice. */
$fired = [];
$runtime = new Runtime(deterministic: true, idle: Idle::after(0.1, static function () use (&$fired): void {
    $fired[] = Scheduler::current()->now();
}));
$runtime->run(static function (Context $c): void {
    Time::sleep(0.5);
    $c->parallel([static fn (): int => 1, static fn (): int => 2]);
    Time::sleep(0.5);
});
$results['deterministic_two_periods'] = $fired;
$assert($fired === [100_000_000, 600_000_000], 'deterministic: two idle periods fire twice');

/** Sleeps shorter than the threshold never fire. */
$fired = 0;
$runtime = new Runtime(deterministic: true, idle: Idle::after(0.1, static function () use (&$fired): void {
    $fired++;
}));
$runtime->run(static function (): void {
    for ($i = 0; $i < 10; $i++) {
        Time::sleep(0.05);
    }
});
$results['deterministic_short_sleeps'] = $fired;
$assert($fired === 0, 'deterministic: sleeps shorter than the threshold never fire');

/** A `$main` that returns at once never fires and never holds `run()` open. */
$fired = 0;
$counter = static function () use (&$fired): void {
    $fired++;
};
new Runtime(deterministic: true, idle: Idle::after(0.1, $counter))->run(static fn (): int => 1);
$start = hrtime(true);
new Runtime(idle: Idle::after(0.5, $counter))->run(static fn (): int => 1);
$elapsedMs = intdiv(hrtime(true) - $start, 1_000_000);
$results['immediate_return'] = ['fired' => $fired, 'real_ms' => $elapsedMs];
$assert($fired === 0, 'immediate return: never fires');
$assert($elapsedMs < 250, 'immediate return: run() is not held open by the idle hook');

/**
 * Real clock: fires during a pure fd wait (no timer parked anywhere). A burn's work units
 * take a different time on every CPU and build, so the burn grows until one lasts at least
 * 90 ms, three times the 30 ms threshold.
 */
$burnUnits = 10_000_000;
while ($burnUnits < 10_000_000_000) {
    $burnStart = hrtime(true);
    new Runtime()->run(static fn () => Cpu::burn($burnUnits));
    if (hrtime(true) - $burnStart >= 90_000_000) {
        break;
    }
    $burnUnits *= 4;
}
$fireAt = [];
$runtime = new Runtime(idle: Idle::after(0.03, static function () use (&$fireAt): void {
    $fireAt[] = hrtime(true);
}));
$doneAt = $runtime->run(static function () use ($burnUnits): int {
    Cpu::burn($burnUnits);

    return hrtime(true);
});
$results['real_fd_wait'] = count($fireAt);
$assert(count($fireAt) === 1, 'real: a pure fd wait fires once');
$assert(isset($fireAt[0]) && $fireAt[0] < $doneAt, 'real: the fd-wait idle fires before the offload completes');

/** Real clock: fires before a longer timer. */
$fireAt = [];
$runtime = new Runtime(idle: Idle::after(0.02, static function () use (&$fireAt): void {
    $fireAt[] = hrtime(true);
}));
$start = hrtime(true);
$doneAt = $runtime->run(static function (): int {
    Time::sleep(0.2);

    return hrtime(true);
});
$firstMs = isset($fireAt[0]) ? intdiv($fireAt[0] - $start, 1_000_000) : null;
$results['real_timer_wait'] = ['fired' => count($fireAt), 'first_ms' => $firstMs];
$assert(count($fireAt) === 1, 'real: a 200 ms sleep with a 20 ms threshold fires once');
$assert($firstMs !== null && $firstMs >= 20 && $fireAt[0] < $doneAt, 'real: the idle fires after the threshold and before the timer');

/** A throwing callback and a parking callback land in faults(); main completes; the next period fires. */
foreach (['throws' => static function (): void {
    throw new \RuntimeException('idle callback threw');
}, 'parks' => static function (): void {
    Time::sleep(0.01);
}] as $kind => $misbehave) {
    $calls = 0;
    $runtime = new Runtime(deterministic: true, idle: Idle::after(0.1, static function () use (&$calls, $misbehave): void {
        $calls++;
        if ($calls === 1) {
            $misbehave();
        }
    }));
    $outcome = $runtime->run(static function (): array {
        Time::sleep(0.5);
        Time::sleep(0.5);

        return array_map(
            static fn (\Throwable $fault): string => $fault::class,
            Scheduler::current()->faults(),
        );
    });
    $results["misbehaving_{$kind}"] = ['calls' => $calls, 'faults' => $outcome];
    $want = $kind === 'throws' ? \RuntimeException::class : \LogicException::class;
    $assert($outcome === [$want], "{$kind}: the callback's throw is caught into faults()");
    $assert($calls === 2, "{$kind}: main completes and the next idle period fires");
}

/** The callback's gc_collect_cycles() collects cycles built before the idle, destructors inline. */
$collected = null;
$destructed = 0;
$destructedAtCollect = null;
$runtime = new Runtime(deterministic: true, idle: Idle::after(0.1, static function () use (&$collected, &$destructed, &$destructedAtCollect): void {
    $collected = gc_collect_cycles();
    $destructedAtCollect = $destructed;
}));
$runtime->run(static function () use (&$destructed): void {
    for ($i = 0; $i < 100; $i++) {
        $node = new class (static function () use (&$destructed): void {
            $destructed++;
        }) {
            public ?object $self = null;

            public function __construct(private \Closure $onDestruct) {}

            public function __destruct()
            {
                ($this->onDestruct)();
            }
        };
        $node->self = $node;
        unset($node);
    }
    Time::sleep(1.0);
});
$results['gc'] = ['collected' => $collected, 'destructed_at_collect' => $destructedAtCollect];
$assert(is_int($collected) && $collected > 0, 'gc: the idle callback collects the built cycles');
$assert($destructedAtCollect === 100, 'gc: the collected cycles destruct inline, before the callback returns');

/** A loop that settles a deadlock never fires and never waits for the threshold. */
$fired = 0;
$start = hrtime(true);
foreach ([true, false] as $deterministic) {
    $deadlock = new Runtime(deterministic: $deterministic, idle: Idle::after(0.5, $counter))->run(
        static fn (Context $c): array => $c->parallel([
            static fn (Context $x): mixed => $x->channel(1)->receive(),
        ]),
    );
    $assert(
        $deadlock[0] instanceof HostFault && $deadlock[0]->reason === 'deadlock',
        'deadlock: still settles as HostFault(deadlock) with an idle hook installed',
    );
}
$elapsedMs = intdiv(hrtime(true) - $start, 1_000_000);
$results['deadlock'] = ['fired' => $fired, 'real_ms' => $elapsedMs];
$assert($fired === 0, 'deadlock: the idle hook never fires in the deadlock branch');
$assert($elapsedMs < 250, 'deadlock: the idle hook does not delay the deadlock fault');

/** Idle refuses a threshold that is not a positive, representable duration. */
foreach (['zero' => 0.0, 'negative' => -1.0, 'nan' => NAN, 'infinite' => INF] as $name => $seconds) {
    $refused = false;
    try {
        Idle::after($seconds, static function (): void {});
    } catch (\LogicException) {
        $refused = true;
    }
    $assert($refused, "Idle::after refuses a {$name} threshold");
}

/** One idle hook per scheduler. */
$scheduler = new Scheduler(true);
$scheduler->onIdle(1, static function (): void {});
$second = false;
try {
    $scheduler->onIdle(1, static function (): void {});
} catch (\LogicException) {
    $second = true;
}
$assert($second, 'a second onIdle on one scheduler throws');

/** An idle callback due exactly at the integer ceiling still fires. */
$maximumScheduler = new Scheduler(true);
$maximumFired = false;
$maximumFiber = $maximumScheduler->fiber(static function () use ($maximumScheduler): void {
    $maximumScheduler->parkOnTimer(PHP_INT_MAX);
}, null);
$maximumScheduler->onIdle(PHP_INT_MAX, static function () use (&$maximumFired): void {
    $maximumFired = true;
});
$maximumScheduler->enqueue($maximumFiber);
$maximumScheduler->run();
$assert($maximumFired, 'an idle callback due at PHP_INT_MAX fires');

/** An idle deadline that exceeds the ceiling refuses only after structured root teardown. */
$overflowReaped = false;
$overflowRefused = false;
try {
    new Runtime(deterministic: true, idle: Idle::after(0.000_000_006, static function (): void {}))->run(
        static function (Context $context) use (&$overflowReaped): void {
            $context->onReap(static function () use (&$overflowReaped): void {
                $overflowReaped = true;
            });
            Time::sleepNanoseconds(PHP_INT_MAX - 5);
            Time::sleepNanoseconds(5);
        },
    );
} catch (\Ripht\Runtime\ClockRefused) {
    $overflowRefused = true;
}
$assert($overflowRefused, 'an overflowing idle deadline is refused');
$assert($overflowReaped, 'an overflowing idle deadline still reaps the root');

echo json_encode(['ok' => $failures === [], 'failures' => $failures, 'results' => $results], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
