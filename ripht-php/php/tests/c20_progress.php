<?php

declare(strict_types=1);

/**
 * C20 (#10) — the scope's OPT-IN progress channel: the UPWARD/OUTPUT edge, dual to
 * `carried()`'s downward/input edge. A work reports opaque updates via `Context::report`
 * that flow UP to a consumer reading a `Channel<Progress>` WHILE the work runs; core
 * stamps `Progress::source` (the reporting scope's `spl_object_id`) so a fan-in sink
 * demuxes. `withProgress` inherits the sink down the whole subtree (no re-threading),
 * `observed()` gates expensive bodies, and `report()` is a non-blocking, drop-on-full
 * try-send that NEVER blocks or faults the observed work. Same-scheduler, coroutine-
 * scoped, no native. Straight-line, no async/await.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c20_progress -- --test-threads=1
 *   ./target/debug/run_php php/tests/c20_progress.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Channel\ChannelClosed;
use Ripht\Contract\Context;
use Ripht\Progress;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * 1) Opt-in read-while-running: a spawned work reports N opaque updates; the consumer
 *    receives all N (bodies intact) WHILE the work is still running. A rendezvous ack
 *    interleaves one consumer read between each report, and a `$finished` flag proves
 *    every read lands before the work returns.
 */
$t1 = new Runtime()->run(static function (Context $c): array {
    $sink = $c->channel(1);
    $work = $c->withProgress($sink);
    $ack = $c->channel(0);
    $finished = false;
    $work->spawn(static function (Context $w) use ($ack, &$finished): void {
        for ($i = 0; $i < 3; $i++) {
            $w->report(['step' => $i]);
            $ack->receive();
        }
        $finished = true;
        $ack->receive();
    });

    $received = [];
    $whileRunning = [];
    for ($i = 0; $i < 3; $i++) {
        $p = $sink->receive();
        $received[] = $p->body['step'];
        $whileRunning[] = $finished === false;
        $ack->send(null);
    }
    $ack->send(null);

    return ['received' => $received, 'whileRunning' => $whileRunning];
});
$assert($t1['received'] === [0, 1, 2], 'read-while-running: the consumer receives every opaque update in order');
$assert($t1['whileRunning'] === [true, true, true], 'read-while-running: each update is read WHILE the work is still running');

/**
 * 2) Fan-in provenance: two sibling works under the SAME `withProgress` sink both
 *    report; the consumer reads the merged stream and demuxes by `Progress::source`.
 *    The two sources are distinct, and each is stable across its own work's reports.
 */
$t2 = new Runtime()->run(static function (Context $c): array {
    $sink = $c->channel(16);
    $work = $c->withProgress($sink);
    $work->spawn(static function (Context $w): void {
        $w->report(['who' => 'A', 'n' => 0]);
        $w->report(['who' => 'A', 'n' => 1]);
    });
    $work->spawn(static function (Context $w): void {
        $w->report(['who' => 'B', 'n' => 0]);
        $w->report(['who' => 'B', 'n' => 1]);
    });

    /** Drain four updates, grouping each opaque body by its core-stamped source. */
    $bySource = [];
    for ($i = 0; $i < 4; $i++) {
        $p = $sink->receive();
        $bySource[$p->source][] = $p->body['who'];
    }

    return $bySource;
});
$assert(count($t2) === 2, 'fan-in: two sibling works produce two distinct sources');
$assert(
    array_all($t2, static fn (array $whos): bool => count(array_unique($whos)) === 1),
    'fan-in: each source is stable across its own reports (no cross-talk between works)',
);
$assert(
    array_all($t2, static fn (array $whos): bool => count($whos) === 2),
    'fan-in: every update from both works is received (two each)',
);
$demuxed = array_map(static fn (array $whos): string => $whos[0], array_values($t2));
sort($demuxed);
$assert($demuxed === ['A', 'B'], 'fan-in: the two sources demux to the two distinct works A and B');

/**
 * 3) Subtree depth, no re-threading: a deep descendant (child-of-child-of-child)
 *    reports to the SAME inherited sink without the sink appearing in any intermediate
 *    call signature. `observed()` is true at that depth.
 */
$t3 = new Runtime()->run(static function (Context $c): Progress {
    $sink = $c->channel(4);
    $work = $c->withProgress($sink);
    $work->spawn(static function (Context $lvl1): void {
        $lvl1->spawn(static function (Context $lvl2): void {
            $lvl2->spawn(static function (Context $lvl3): void {
                /** No sink was ever passed down these signatures — it is inherited. */
                $lvl3->report(['depth' => 3, 'observed' => $lvl3->observed()]);
            });
        });
    });

    return $sink->receive();
});
$assert($t3->body === ['depth' => 3, 'observed' => true], 'subtree depth: a child-of-child reports to the inherited sink with no re-threading');
$assert(is_int($t3->source) && $t3->source > 0, 'subtree depth: the deep report carries a core-stamped integer source');

/**
 * 4) Zero-cost when unobserved: a work with NO `withProgress` in its ancestry sees
 *    `observed() === false`, and `report()` is a no-op — nothing sent, nothing thrown.
 */
$t4 = new Runtime()->run(static function (Context $c): array {
    $observed = [];
    $threw = false;
    $ack = $c->channel(0);
    $c->spawn(static function (Context $w) use (&$observed, &$threw, $ack): void {
        $observed[] = $w->observed();
        try {
            $w->report('nobody-listening');
        } catch (\Throwable) {
            $threw = true;
        }
        $ack->send(null);
    });
    $ack->receive();

    return ['observed' => $observed, 'threw' => $threw, 'rootObserved' => $c->observed()];
});
$assert($t4['observed'] === [false], 'zero-cost: an unobserved work reports observed() === false');
$assert($t4['threw'] === false, 'zero-cost: report() on an unobserved scope is a silent no-op, never a throw');
$assert($t4['rootObserved'] === false, 'zero-cost: a scope with no withProgress ancestry is unobserved');

/**
 * 5) Full sink drops, work never blocks: fill a bounded sink and DON'T read it — the
 *    work reports past capacity, report() returns immediately (never parks), the work
 *    COMPLETES, the excess is dropped, and the earlier buffered updates remain
 *    receivable. The `$done` rendezvous fires only after all ten reports, proving the
 *    reporter was never parked by a full sink.
 */
$t5 = new Runtime()->run(static function (Context $c): array {
    $sink = $c->channel(2);
    $work = $c->withProgress($sink);
    $done = $c->channel(0);
    $completed = false;
    $work->spawn(static function (Context $w) use ($done, &$completed): void {
        for ($i = 0; $i < 10; $i++) {
            $w->report($i);
        }
        $completed = true;
        $done->send(null);
    });
    $done->receive();
    $sink->close();
    $received = [];
    try {
        while (true) {
            $received[] = $sink->receive()->body;
        }
    } catch (ChannelClosed) {
        /** Drained. */
    }

    return ['completed' => $completed, 'received' => $received];
});
$assert($t5['completed'] === true, 'full sink: report never blocks — the work runs to completion with the sink full');
$assert($t5['received'] === [0, 1], 'full sink: the earlier buffered updates are still receivable, the excess dropped');

/**
 * 6) Consumer goes away: the progress sink is CLOSED before the work runs; the work
 *    keeps reporting into it and STILL completes — no hang, no throw. Turning on
 *    observation must never alter or halt the observed work (observer-effect).
 */
$t6 = new Runtime()->run(static function (Context $c): array {
    $sink = $c->channel(2);
    $work = $c->withProgress($sink);
    $ack = $c->channel(0);
    $sink->close();
    $completed = false;
    $threw = false;
    $work->spawn(static function (Context $w) use ($ack, &$completed, &$threw): void {
        try {
            for ($i = 0; $i < 100; $i++) {
                $w->report($i);
            }
            $completed = true;
        } catch (\Throwable) {
            $threw = true;
        }
        $ack->send(null);
    });
    $ack->receive();

    return ['completed' => $completed, 'threw' => $threw];
});
$assert($t6['completed'] === true, 'consumer gone: the work completes even though every report hits a closed sink');
$assert($t6['threw'] === false, 'consumer gone: a closed sink never faults the reporting work');

/**
 * 7) Input/output independence: a scope with BOTH `withCarried($env)` and
 *    `withProgress($sink)` — `carried()` returns the env (input edge) and `report()`
 *    reaches the sink (output edge); the two edges do not interfere, and neither leaks
 *    back onto the untouched root.
 */
$t7 = new Runtime()->run(static function (Context $c): array {
    $sink = $c->channel(4);
    $env = ['db' => 'conn-1'];
    $both = $c->withCarried($env)->withProgress($sink);
    $carriedSeen = null;
    $both->spawn(static function (Context $w) use (&$carriedSeen): void {
        $carriedSeen = $w->carried();
        $w->report('from-work');
    });
    $p = $sink->receive();

    return ['carried' => $carriedSeen, 'progress' => $p->body, 'carriedAfter' => $c->carried()];
});
$assert($t7['carried'] === ['db' => 'conn-1'], 'independence: carried() returns the input env under a dual-edge scope');
$assert($t7['progress'] === 'from-work', 'independence: report() reaches the output sink under a dual-edge scope');
$assert($t7['carriedAfter'] === null, 'independence: the derived edges leave the root scope untouched');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
