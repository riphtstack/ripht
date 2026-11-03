<?php

declare(strict_types=1);

/**
 * The no-await scheduler + nursery. Straight-line code, zero async/await:
 * concurrency, Threw-on-throw, bounded concurrency, deterministic ordering, and
 * structured close (no orphan).
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/scheduler.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Outcome\Completed;
use Ripht\Contract\Context;
use Ripht\Outcome\Threw;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** 1) Concurrency (real time): three 20ms sleeps run concurrently — ~one delay, not the sum. No await. */
$t0 = hrtime(true);
$results = new Runtime()->run(static fn (Context $c): array => $c->parallel([
    static function (Context $x): string { Time::sleep(0.02); return 'a'; },
    static function (Context $x): string { Time::sleep(0.02); return 'b'; },
    static function (Context $x): string { Time::sleep(0.02); return 'c'; },
]));
$elapsedMs = (hrtime(true) - $t0) / 1_000_000;
$assert(count($results) === 3, 'parallel returns one completion per work');
$assert(
    ($results[0] instanceof Completed && $results[0]->value === 'a')
        && ($results[1] instanceof Completed && $results[1]->value === 'b')
        && ($results[2] instanceof Completed && $results[2]->value === 'c'),
    'each work completes with its value',
);
$assert($elapsedMs < 45.0, "ran concurrently, not serially (elapsed {$elapsedMs}ms; serial ~60ms)");

/** 2) A throwing work surfaces as Threw (a value), never crashes the scheduler. */
$thrown = new Runtime()->run(static fn (Context $c): array => $c->parallel([
    static function (Context $x): string { throw new \RuntimeException('boom'); },
]));
$assert($thrown[0] instanceof Threw && $thrown[0]->class === 'RuntimeException', 'a throw becomes a Threw completion');

/** 3) Bounded concurrency: maxInFlight=1 runs the three 20ms sleeps serially (~60ms). */
$t1 = hrtime(true);
new Runtime()->run(static fn (Context $c): array => $c->parallel([
    static function (Context $x): string { Time::sleep(0.02); return 'a'; },
    static function (Context $x): string { Time::sleep(0.02); return 'b'; },
    static function (Context $x): string { Time::sleep(0.02); return 'c'; },
], maxInFlight: 1));
$serialMs = (hrtime(true) - $t1) / 1_000_000;
$assert($serialMs > 50.0, "maxInFlight=1 ran serially (elapsed {$serialMs}ms; concurrent would be ~20ms)");

/** 4) Deterministic ordering: virtual time fires timers by due order, reproducibly. */
$order = [];
(Runtime::deterministic())->run(static function (Context $c) use (&$order): array {
    return $c->parallel([
        static function (Context $x) use (&$order): string { Time::sleep(0.03); $order[] = 'a'; return 'a'; },
        static function (Context $x) use (&$order): string { Time::sleep(0.01); $order[] = 'b'; return 'b'; },
        static function (Context $x) use (&$order): string { Time::sleep(0.02); $order[] = 'c'; return 'c'; },
    ]);
});
$assert($order === ['b', 'c', 'a'], 'deterministic completion order by due time (got: ' . implode(',', $order) . ')');

/** 5) Structured close: a bare spawn is awaited at the context's close — no orphan. */
$flag = 'not-run';
new Runtime()->run(static function (Context $c) use (&$flag): void {
    $c->spawn(static function (Context $x) use (&$flag): void {
        Time::sleep(0.01);
        $flag = 'child-ran';
    });
    /** Main returns immediately; the root close must await the spawned child. */
});
$assert($flag === 'child-ran', 'structured close awaited the spawned child (no orphan)');

/** 6) Five fresh runs settle cleanly, and a bare parallel leaves no collectable cycle. */
gc_collect_cycles();
for ($run = 0; $run < 5; $run++) {
    $repeat = new Runtime()->run(static fn (Context $c): array => $c->parallel([
        static fn (Context $x): int => 20,
        static fn (Context $x): int => 22,
    ]));
    $assert(
        $repeat[0] instanceof Completed
            && $repeat[0]->value === 20
            && $repeat[1] instanceof Completed
            && $repeat[1]->value === 22,
        "fresh parallel run {$run} settled both slots",
    );
    unset($repeat);
}
$collected = gc_collect_cycles();
$assert($collected === 0, "five bare parallel runs left zero collectable cycles (collected {$collected})");

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
