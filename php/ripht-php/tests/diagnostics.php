<?php

declare(strict_types=1);

/**
 * The two diagnostic readings. `Context::diagnostics()` reads one context's subtree: the
 * fiber-local records its live fibers hold, and how many times a fiber bound under it resumed
 * from a park. The root counts a spawned fiber's record before the fiber first runs. A leaked
 * suspended fiber shows on its own unit and on the root, never on a sibling; a unit that
 * sleeps N times reads N wakes; a sibling's wakes stay its own; a fiber that never parks reads
 * none; a parent reads its children's wakes plus its own, while they run and after they end; a
 * cancel and a hold's end are wakes; a fiber that rebinds to a shield and back keeps its wakes
 * on its unit, and the root's count never drops. `Scheduler::diagnostics()` reads the whole
 * run: its records and wakes match the root's, waits grow, and a wait with a timer pending and
 * a handle parked polls with a bound. Under a boot file the run's reading counts an unbound
 * live record that the context `$main` receives does not. Every case runs under the
 * deterministic and the real runtime, and the two result sets must be identical.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/diagnostics.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Io;
use Ripht\Runtime\Context as RuntimeContext;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

const LOOPED_SLEEPS = 5;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$waitFor = static function (callable $condition, string $label) use (&$failures): void {
    $started = hrtime(true);
    while (!$condition()) {
        if ((hrtime(true) - $started) / 1e9 > 2.0) {
            $failures[] = "timed out waiting for {$label}";

            return;
        }
        Time::sleep(0.001);
    }
};

/** @return array<string, mixed> */
$scenario = static function (Runtime $runtime) use ($waitFor): array {
    $r = [];

    $runtime->run(static function (Context $c) use (&$r, $waitFor): void {
        $before = $c->diagnostics()->liveBindings;
        $c->spawn(static fn (): null => null);
        $r['root_live_counts_a_spawn_before_it_runs'] = $c->diagnostics()->liveBindings - $before;
        Time::sleep(0.001);

        $gate = $c->channel(1);
        $leaky = null;
        $clean = null;
        $c->spawn(static function (Context $unit) use ($gate, &$leaky): void {
            $leaky = $unit;
            $unit->spawn(static fn (): mixed => $gate->receive());
        });
        $c->spawn(static function (Context $unit) use (&$clean): void {
            $clean = $unit;
            Time::sleep(0.001);
        });
        $waitFor(
            static function () use (&$leaky, &$clean): bool {
                return $leaky instanceof Context
                    && $clean instanceof Context
                    && $clean->diagnostics()->liveBindings === 0;
            },
            'the short sibling to settle',
        );
        assert($leaky instanceof Context && $clean instanceof Context);
        $r['leaky_live_while_parked'] = $leaky->diagnostics()->liveBindings;
        $r['sibling_live'] = $clean->diagnostics()->liveBindings;
        $r['root_live_while_parked'] = $c->diagnostics()->liveBindings;
        $gate->send('release');
        $waitFor(
            static fn (): bool => $leaky->diagnostics()->liveBindings === 0,
            'the parked child to settle',
        );
        $r['leaky_live_after_settling'] = $leaky->diagnostics()->liveBindings;
        $r['root_live_after_settling'] = $c->diagnostics()->liveBindings;

        $once = null;
        $looped = null;
        $neverParks = null;
        $c->spawn(static function (Context $unit) use (&$once): void {
            $once = $unit;
            Time::sleep(0.001);
        });
        $c->spawn(static function (Context $unit) use (&$looped): void {
            $looped = $unit;
            for ($i = 0; $i < LOOPED_SLEEPS; $i++) {
                Time::sleep(0.0005);
            }
        });
        $c->spawn(static function (Context $unit) use (&$neverParks): void {
            $neverParks = $unit;
            $sum = 0;
            for ($i = 0; $i < 1_000; $i++) {
                $sum += $i;
            }
        });
        $waitFor(
            static function () use (&$once, &$looped, &$neverParks): bool {
                return $once instanceof Context
                    && $looped instanceof Context
                    && $neverParks instanceof Context
                    && $once->diagnostics()->liveBindings === 0
                    && $looped->diagnostics()->liveBindings === 0
                    && $neverParks->diagnostics()->liveBindings === 0;
            },
            'the wake-count children to settle',
        );
        assert($once instanceof Context && $looped instanceof Context && $neverParks instanceof Context);
        $r['wakes_slept_once'] = $once->diagnostics()->wakes;
        $r['wakes_looped'] = $looped->diagnostics()->wakes;
        $r['wakes_never_parked'] = $neverParks->diagnostics()->wakes;

        $parent = null;
        $c->parallel([static function (Context $unit) use (&$parent): void {
            $parent = $unit;
            $unit->spawn(static fn (): null => Time::sleep(0.001));
            $unit->spawn(static function (): void {
                for ($i = 0; $i < LOOPED_SLEEPS; $i++) {
                    Time::sleep(0.0005);
                }
            });
        }]);
        assert($parent instanceof Context);
        $r['wakes_parent_with_children'] = $parent->diagnostics()->wakes;

        $live = null;
        $liveGate = $c->channel(1);
        $liveReady = $c->channel(1);
        $c->spawn(static function (Context $unit) use ($liveGate, $liveReady, &$live): void {
            $unit->spawn(static function () use ($liveGate, $liveReady): void {
                Time::sleep(0.0005);
                Time::sleep(0.0005);
                $liveReady->send('ready');
                $liveGate->receive();
            });
            $liveReady->receive();
            $live = $unit->diagnostics()->wakes;
            $liveGate->send('release');
        });
        $waitFor(static function () use (&$live): bool {
            return $live !== null;
        }, 'the live wake reading');
        $r['wakes_read_while_fibers_live'] = $live;

        $rebound = null;
        $rootReads = [];
        $c->spawn(static function (Context $unit) use ($c, &$rebound, &$rootReads): void {
            assert($unit instanceof RuntimeContext);
            $scheduler = Scheduler::current();
            $fiber = \Fiber::getCurrent();
            assert($fiber !== null);
            $bound = $scheduler->contextOf($fiber);
            assert($bound !== null);
            $rootReads[] = $c->diagnostics()->wakes;
            $scheduler->bindContext($fiber, $unit->shieldUntil(PHP_INT_MAX));
            Time::sleep(0.0005);
            Time::sleep(0.0005);
            $rootReads[] = $c->diagnostics()->wakes;
            $during = $unit->diagnostics()->wakes;
            $scheduler->bindContext($fiber, $bound);
            $rootReads[] = $c->diagnostics()->wakes;
            $rebound = [$during, $unit->diagnostics()->wakes];
        });
        $waitFor(
            static function () use (&$rebound, &$rootReads): bool {
                return $rebound !== null && count($rootReads) === 3;
            },
            'the rebound wake readings',
        );
        $r['wakes_rebound_during_and_after'] = $rebound;
        $r['root_wakes_never_decrease_across_rebind'] = count($rootReads) === 3
            && $rootReads[0] <= $rootReads[1] && $rootReads[1] <= $rootReads[2];

        $cancelled = null;
        $held = null;
        $c->spawn(static function (Context $unit) use (&$cancelled): void {
            $cancelled = $unit;
            Time::sleep(10.0);
        });
        $c->spawn(static function (Context $unit) use (&$held): void {
            $held = $unit;
            $unit->awaitCancel();
        });
        Time::sleep(0.001);
        assert($cancelled instanceof Context && $held instanceof Context);
        $cancelled->cancel();
        $held->cancel();
        $waitFor(
            static fn (): bool => $cancelled->diagnostics()->wakes === 1
                && $held->diagnostics()->wakes === 1,
            'the cancelled fibers to wake',
        );
        $r['wakes_cancelled_sleep'] = $cancelled->diagnostics()->wakes;
        $r['wakes_cancelled_hold'] = $held->diagnostics()->wakes;

        $scheduler = Scheduler::current();
        $run = $scheduler->diagnostics();
        $rootReading = $c->diagnostics();
        $r['run_matches_root'] = $run->liveBindings === $rootReading->liveBindings && $run->wakes === $rootReading->wakes;
        $before = $scheduler->diagnostics();
        $pipe = $scheduler->pipe();
        $scheduler->holdClock($pipe['read'], false);
        $c->spawn(static fn (): string => Io::read($pipe['read']));
        Time::sleep(0.002);
        Io::write($pipe['write'], 'x');
        Time::sleep(0.001);
        $after = $scheduler->diagnostics();
        $scheduler->closeHandle($pipe['read']);
        $scheduler->closeHandle($pipe['write']);
        $r['loop_waits_grew'] = $after->waits > $before->waits;
        $r['loop_bounded_with_timer_and_handle'] = $after->boundedPolls > $before->boundedPolls;
        $r['loop_no_unbounded_with_timer_pending'] = $after->unboundedPolls === $before->unboundedPolls;
    });

    return $r;
};

$expected = [
    'root_live_counts_a_spawn_before_it_runs' => 1,
    'leaky_live_while_parked' => 2,
    'sibling_live' => 0,
    'root_live_while_parked' => 3,
    'leaky_live_after_settling' => 0,
    'root_live_after_settling' => 1,
    'wakes_slept_once' => 1,
    'wakes_looped' => LOOPED_SLEEPS,
    'wakes_never_parked' => 0,
    'wakes_parent_with_children' => 1 + LOOPED_SLEEPS + 1,
    'wakes_read_while_fibers_live' => 1 + 2,
    'wakes_rebound_during_and_after' => [2, 2],
    'root_wakes_never_decrease_across_rebind' => true,
    'wakes_cancelled_sleep' => 1,
    'wakes_cancelled_hold' => 1,
    'run_matches_root' => true,
    'loop_waits_grew' => true,
    'loop_bounded_with_timer_and_handle' => true,
    'loop_no_unbounded_with_timer_pending' => true,
    'booted_run_live' => 2,
    'booted_main_live' => 1,
];

/**
 * Under a boot file `$main` receives a child of the root, so an unbound live record shows in
 * the run's reading and not in the context `$main` holds.
 *
 * @return array<string, mixed>
 */
$booted = static function (bool $deterministic): array {
    $apps = Apps::single(new AppEntry(__DIR__ . '/fixtures/boot/app.php'));

    return new Runtime(deterministic: $deterministic, apps: $apps)->run(static function (Context $c): array {
        $scheduler = Scheduler::current();
        $unbound = $scheduler->fiber(static fn (): mixed => \Fiber::suspend(), null);
        $unbound->start();
        $result = [
            'booted_run_live' => $scheduler->diagnostics()->liveBindings,
            'booted_main_live' => $c->diagnostics()->liveBindings,
        ];
        unset($unbound);

        return $result;
    });
};

$modes = [
    'deterministic' => [...$scenario(Runtime::deterministic()), ...$booted(true)],
    'real' => [...$scenario(new Runtime()), ...$booted(false)],
];
foreach ($modes as $mode => $results) {
    foreach ($expected as $label => $want) {
        $got = $results[$label] ?? null;
        $assert($got === $want, "{$mode}: {$label} (want " . json_encode($want) . ', got ' . json_encode($got) . ')');
    }
}
$assert($modes['deterministic'] === $modes['real'], 'deterministic and real runtimes give identical results');

echo json_encode(['ok' => $failures === [], 'failures' => $failures, 'results' => $modes], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
