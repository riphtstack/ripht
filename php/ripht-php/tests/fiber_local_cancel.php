<?php

declare(strict_types=1);

/**
 * Fiber-local storage under cancellation: a `bound()` extent parked when its context is
 * cancelled — by a deadline, an explicit cancel, an ancestor's cancel, or a faulting
 * sibling — restores the enclosing binding before the work settles `Cancelled`; an
 * `Unwind` restores and settles `Completed`; a throw from the root `$main` restores
 * before `run()` rethrows it; a scheduled fiber destroyed while suspended runs its
 * `finally`, and its record is gone. Every case runs under the deterministic and the
 * real runtime, and the two result sets must be identical.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/fiber_local_cancel.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\Local\RequestId;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\Completed;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;
use Ripht\Unwind;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * @param \Closure(): Runtime $runtime
 * @return array<string, mixed>
 */
$scenario = static function (\Closure $runtime): array {
    $id = static fn (): ?string => RequestId::current()?->value;
    $r = [];
    $outcome = static fn (Completion $c): string => match (true) {
        $c instanceof Completed => 'completed',
        $c instanceof Cancelled => 'cancelled:' . $c->cause->name,
        default => $c::class,
    };

    /**
     * A work that binds `outer`, then parks under `inner` until something cancels it,
     * and records what is bound once the inner extent has unwound, and again from its
     * `onReap` hook after the outer one has.
     *
     * @return \Closure(Context): mixed
     */
    $victim = static function (string $label) use ($id, &$r): \Closure {
        return static function (Context $x) use ($id, $label, &$r): mixed {
            $x->onReap(static function () use ($id, $label, &$r): void {
                $r["{$label}_after_outer"] = $id();
            });

            return new RequestId('outer')->bound(static function () use ($id, $label, &$r): mixed {
                try {
                    return new RequestId('inner')->bound(static function (): string {
                        Time::sleep(1.0);

                        return 'never';
                    });
                } finally {
                    $r["{$label}_restored"] = $id();
                }
            });
        };
    };

    $runtime()->run(static function (Context $c) use ($id, $victim, $outcome, &$r): void {
        $deadline = $c->withDeadline(0.005)->parallel([$victim('deadline')]);
        $r['deadline'] = $outcome($deadline[0]);

        $victimContext = null;
        $explicit = $c->parallel([
            static function (Context $x) use ($victim, &$victimContext): mixed {
                $victimContext = $x;

                return $victim('explicit')($x);
            },
            static function () use (&$victimContext): void {
                Time::sleep(0.001);
                $victimContext?->cancel();
            },
        ]);
        $r['explicit'] = $outcome($explicit[0]);

        $scope = $c->child();
        $parent = $c->parallel([
            static fn (): mixed => $scope->parallel([$victim('parent')])[0],
            static function () use ($scope): void {
                Time::sleep(0.001);
                $scope->cancel();
            },
        ]);
        $inner = $parent[0] instanceof Completed ? $parent[0]->value : null;
        $r['parent'] = $inner instanceof Completion ? $outcome($inner) : 'no inner completion';

        $sibling = $c->parallel([
            $victim('sibling'),
            static function (): never {
                Time::sleep(0.001);

                throw new \RuntimeException('sibling fault');
            },
        ]);
        $r['sibling'] = $outcome($sibling[0]);

        $unwind = $c->parallel([
            static function () use ($id, &$r): mixed {
                return new RequestId('outer')->bound(static function () use ($id, &$r): mixed {
                    try {
                        return new RequestId('inner')->bound(static fn (): never => throw new Unwind('early'));
                    } finally {
                        $r['unwind_restored'] = $id();
                    }
                });
            },
        ]);
        $r['unwind'] = $outcome($unwind[0]) . ':' . (is_string($unwind[0]->valueOr(null)) ? $unwind[0]->value() : '');

        /**
         * A scheduled fiber destroyed while suspended inside `bound()` still runs its
         * `finally`; its record leaves the live count and its bound value is freed.
         */
        $scheduler = Scheduler::current();
        $before = $c->diagnostics()->liveBindings;
        $value = new RequestId('destroyed');
        $weak = \WeakReference::create($value);
        $fiber = $scheduler->fiber(static function () use ($value, &$r): void {
            try {
                $value->bound(static fn (): mixed => \Fiber::suspend());
            } finally {
                $r['destroyed_ran_finally'] = true;
            }
        }, Scheduler::currentBindings());
        unset($value);
        $fiber->start();
        $r['destroyed_live_while_suspended'] = $c->diagnostics()->liveBindings - $before;
        unset($fiber);
        gc_collect_cycles();
        $r['destroyed_live_after'] = $c->diagnostics()->liveBindings - $before;
        $r['destroyed_value_freed'] = $weak->get() === null;
    });

    try {
        $runtime()->run(static function () use ($id, &$r): void {
            try {
                new RequestId('root')->bound(static fn (): never => throw new \RuntimeException('main'));
            } finally {
                $r['root_restored'] = $id();
            }
        });
        $r['root_rethrown'] = false;
    } catch (\RuntimeException $e) {
        $r['root_rethrown'] = $e->getMessage();
    }

    return $r;
};

$expected = [
    'deadline' => 'cancelled:Deadline',
    'deadline_restored' => 'outer',
    'deadline_after_outer' => null,
    'explicit' => 'cancelled:Explicit',
    'explicit_restored' => 'outer',
    'explicit_after_outer' => null,
    'parent' => 'cancelled:ParentCancel',
    'parent_restored' => 'outer',
    'parent_after_outer' => null,
    'sibling' => 'cancelled:SiblingFault',
    'sibling_restored' => 'outer',
    'sibling_after_outer' => null,
    'unwind' => 'completed:early',
    'unwind_restored' => 'outer',
    'destroyed_live_while_suspended' => 1,
    'destroyed_ran_finally' => true,
    'destroyed_live_after' => 0,
    'destroyed_value_freed' => true,
    'root_restored' => null,
    'root_rethrown' => 'main',
];

$modes = [
    'deterministic' => $scenario(static fn (): Runtime => Runtime::deterministic()),
    'real' => $scenario(static fn (): Runtime => new Runtime()),
];
foreach ($modes as $mode => $results) {
    foreach ($expected as $label => $want) {
        $assert(array_key_exists($label, $results) && $results[$label] === $want, "{$mode}: {$label}");
    }
}
ksort($modes['deterministic']);
ksort($modes['real']);
$assert($modes['deterministic'] === $modes['real'], 'deterministic and real runtimes give identical results');

echo json_encode(['ok' => $failures === [], 'failures' => $failures, 'results' => $modes], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
