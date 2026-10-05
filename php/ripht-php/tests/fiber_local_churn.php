<?php

declare(strict_types=1);

/**
 * Fiber-local storage leaves nothing behind: 100 batches of 1,000 spawned fibers, each
 * reading a `Shared` instance bound by the root fiber and binding an `Unshared` one of its
 * own, end with only the root fiber's record live and memory flat; 100 finished fibers kept
 * referenced hold none of the values they bound, nor a `Shared` value inherited at spawn once
 * the spawning fiber lets it go. Batches keep the number of simultaneously live fiber
 * stacks bounded. Runs under the deterministic and the real runtime, and the two
 * result sets must be identical.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/fiber_local_churn.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Fixtures\Local\RequestId;
use Ripht\Fixtures\Local\Tracker;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;

const BATCHES = 100;
const PER_BATCH = 1_000;
const KEPT = 100;
const MEMORY_BOUND_BYTES = 256 * 1024;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** @return array<string, mixed> */
$scenario = static function (Runtime $runtime): array {
    $r = [];

    $runtime->run(static function (Context $c) use (&$r): void {
        $scheduler = Scheduler::current();
        $baseline = 0;
        $settled = 0;
        new RequestId('root')->bound(static function () use ($c, &$baseline, &$settled): void {
            $work = static function (): void {
                $tracker = new Tracker();
                $tracker->bound(static fn (): null => $tracker->add(RequestId::current()?->value ?? 'unbound'));
            };
            for ($batch = 0; $batch < BATCHES; $batch++) {
                foreach ($c->parallel(array_fill(0, PER_BATCH, $work)) as $completion) {
                    $settled += $completion->ok ? 1 : 0;
                }
                if ($batch === 0) {
                    gc_collect_cycles();
                    $baseline = memory_get_usage();
                }
            }
        });
        gc_collect_cycles();
        $r['settled'] = $settled;
        $r['memory_within_bound'] = memory_get_usage() - $baseline < MEMORY_BOUND_BYTES;
        $r['live_after_churn'] = $scheduler->liveBindings();

        $kept = [];
        $weak = [];
        $c->parallel(array_fill(0, KEPT, static function () use (&$kept, &$weak): void {
            $value = new RequestId('kept');
            $tracker = new Tracker();
            $weak[] = \WeakReference::create($value);
            $weak[] = \WeakReference::create($tracker);
            $value->bound(static fn (): mixed => $tracker->bound(static fn (): null => $tracker->add($value->value)));
            $kept[] = \Fiber::getCurrent();
        }));
        gc_collect_cycles();
        $r['kept_fibers'] = count(array_filter($kept, static fn (?\Fiber $f): bool => $f instanceof \Fiber && $f->isTerminated()));
        $r['kept_values_freed'] = count(array_filter($weak, static fn (\WeakReference $w): bool => $w->get() === null));
        $r['live_with_kept'] = $scheduler->liveBindings();

        $inheritedWeak = null;
        $keptChild = null;
        $c->parallel([static function (Context $x) use (&$inheritedWeak, &$keptChild): void {
            $value = new RequestId('inherited');
            $inheritedWeak = \WeakReference::create($value);
            $value->bound(static function () use ($x, &$keptChild): void {
                $x->parallel([static function () use (&$keptChild): void {
                    $keptChild = \Fiber::getCurrent();
                }]);
            });
        }]);
        gc_collect_cycles();
        $r['inherited_value_freed'] = $keptChild instanceof \Fiber && $inheritedWeak?->get() === null;
    });

    return $r;
};

$expected = [
    'settled' => BATCHES * PER_BATCH,
    'memory_within_bound' => true,
    'live_after_churn' => 1,
    'kept_fibers' => KEPT,
    'kept_values_freed' => 2 * KEPT,
    'live_with_kept' => 1,
    'inherited_value_freed' => true,
];

$modes = [
    'deterministic' => $scenario(Runtime::deterministic()),
    'real' => $scenario(new Runtime()),
];
foreach ($modes as $mode => $results) {
    foreach ($expected as $label => $want) {
        $assert(array_key_exists($label, $results) && $results[$label] === $want, "{$mode}: {$label}");
    }
}
$assert($modes['deterministic'] === $modes['real'], 'deterministic and real runtimes give identical results');

echo json_encode(['ok' => $failures === [], 'failures' => $failures, 'results' => $modes], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
