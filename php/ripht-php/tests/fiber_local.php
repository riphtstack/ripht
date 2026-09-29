<?php

declare(strict_types=1);

/**
 * Fiber-local storage (`Ripht\Local`): a `Key` bound by `with()` shadows and restores,
 * survives a park, and is invisible to a concurrent sibling; each `Inheritance` policy
 * decides what a spawned fiber receives, for keys and for slots; a `parallel` refill
 * inherits from the caller, not from the sibling that launched it; outside a scheduled
 * fiber (before `run`, inside a user-created `\Fiber`) nothing is bound and every read
 * that needs a binding refuses. Every case runs under the deterministic and the real
 * runtime, and the two result sets must be identical.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/fiber_local.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Local\Inheritance;
use Ripht\Local\Key;
use Ripht\Local\Slot;
use Ripht\Local\Unbound;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** @return array<string, mixed> */
$scenario = static function (Runtime $runtime): array {
    $key = new Key(Inheritance::Inherit);
    $snapshotKey = new Key(Inheritance::Snapshot);
    $isolateKey = new Key(Inheritance::Isolate);
    $r = [];
    $settled = static fn (Completion $c): mixed => $c->ok ? $c->value() : 'unsettled: ' . $c->err();

    $runtime->run(static function (Context $c) use ($key, $snapshotKey, $isolateKey, $settled, &$r): void {
        /** Nesting shadows, and each extent restores what it found. */
        $r['nested'] = $key->with('outer', static fn (): array => [
            $key->get(),
            $key->with('inner', static fn (): mixed => $key->get()),
            $key->get(),
        ]);
        $r['nested_after'] = $key->bound();
        $r['returns_body_value'] = $key->with(1, static fn (): string => 'body');

        /** A throw leaves `with()` unchanged, and every extent it crosses restores. */
        $error = new \RuntimeException('boom');
        try {
            $key->with('x', static function () use ($key, $error, &$r): void {
                try {
                    $key->with('y', static fn (): never => throw $error);
                } catch (\RuntimeException) {
                    $r['throw_inner_restored'] = $key->get();
                }
                $key->with('y', static fn (): never => throw $error);
            });
        } catch (\Throwable $caught) {
            $r['throw_same_object'] = $caught === $error;
        }
        $r['throw_outer_restored'] = $key->bound();

        /** A binding survives a park; the sibling running meanwhile never sees it. */
        $park = $c->parallel([
            static fn (): mixed => $key->with('a', static function () use ($key): mixed {
                Time::sleep(0.001);

                return $key->get();
            }),
            static fn (): mixed => $key->find(),
        ]);
        $r['park_survives'] = $settled($park[0]);
        $r['sibling_sees'] = $settled($park[1]);

        /** A spawned child keeps the spawn-time value after the parent's extent ended. */
        $spawned = [];
        $c->parallel([
            static function (Context $x) use ($key, $snapshotKey, $isolateKey, &$spawned, &$r): void {
                /** Arrow functions capture by value, so the by-reference result threads through closures. */
                $spawn = static function () use ($x, $key, $snapshotKey, $isolateKey, &$spawned): void {
                    $x->spawn(static function () use ($key, $snapshotKey, $isolateKey, &$spawned): void {
                        Time::sleep(0.001);
                        $spawned = [$key->find(), $snapshotKey->find(), $isolateKey->bound()];
                    });
                };
                $key->with('spawn-time', static fn (): mixed => $snapshotKey->with('snap-time', static fn (): mixed => $isolateKey->with('iso-time', $spawn)));
                $r['parent_after_extent'] = [$key->bound(), $snapshotKey->bound(), $isolateKey->bound()];
            },
        ]);
        $r['inherit_snapshot_isolate_child'] = $spawned;
        $r['isolate_key_own_fiber'] = $isolateKey->with('i', static fn (): mixed => $isolateKey->find());

        /** Unbound in a fiber: `find` is null, `get` refuses, `bound` is false. */
        try {
            $r['find_unbound'] = $key->find();
        } catch (\Throwable $e) {
            $r['find_unbound'] = 'threw ' . $e::class;
        }
        try {
            $key->get();
            $r['get_unbound'] = 'returned';
        } catch (Unbound) {
            $r['get_unbound'] = 'refused';
        }

        /** Isolate slot: each fiber starts from the factory; objects never leak across. */
        $made = 0;
        $isolateSlot = new Slot(static function () use (&$made): \ArrayObject {
            $made++;

            return new \ArrayObject();
        }, Inheritance::Isolate);
        $parentObject = $isolateSlot->get();
        $isolateSlot->get();
        $childObject = $settled($c->parallel([static fn (): \ArrayObject => $isolateSlot->get()])[0]);
        $r['isolate_slot_fresh_object'] = $parentObject !== $childObject;
        $r['isolate_slot_factory_calls'] = $made;

        $scalarIsolate = new Slot(static fn (): string => 'init', Inheritance::Isolate);
        $scalarIsolate->set('parent');
        $r['isolate_slot_child'] = $settled($c->parallel([static function () use ($scalarIsolate): string {
            $seen = $scalarIsolate->get();
            $scalarIsolate->set('child');

            return $seen;
        }])[0]);
        $r['isolate_slot_parent_after'] = $scalarIsolate->get();

        /** Snapshot slot: the child starts from the parent's value and is independent after. */
        $snapshotSlot = new Slot(static fn (): string => 'init', Inheritance::Snapshot);
        $r['snapshot_slot_untouched_child'] = $settled($c->parallel([static fn (): string => $snapshotSlot->get()])[0]);
        $snapshotSlot->set('parent');
        $r['snapshot_slot_child'] = $settled($c->parallel([static function () use ($snapshotSlot): string {
            $seen = $snapshotSlot->get();
            $snapshotSlot->set('child');

            return $seen;
        }])[0]);
        $r['snapshot_slot_parent_after'] = $snapshotSlot->get();

        /** Inherit slot: shared from the parent's first touch; before it, the child starts its own cell. */
        $sharedSlot = new Slot(static fn (): string => 'init', Inheritance::Inherit);
        $r['inherit_slot_early_child'] = $settled($c->parallel([static function () use ($sharedSlot): string {
            $sharedSlot->set('early-child');

            return $sharedSlot->get();
        }])[0]);
        $r['inherit_slot_parent_untouched'] = $sharedSlot->get();
        $sharedSlot->set('parent');
        $r['inherit_slot_child_sees'] = $settled($c->parallel([static function () use ($sharedSlot): string {
            $seen = $sharedSlot->get();
            $sharedSlot->set('child');

            return $seen;
        }])[0]);
        $r['inherit_slot_parent_sees_child'] = $sharedSlot->get();

        /** A refill launched from a completing sibling inherits the caller's record. */
        $refillSlot = new Slot(static fn (): string => 'init', Inheritance::Snapshot);
        $refillSlot->set('caller');
        $refill = $key->with('caller-key', static fn (): array => $c->parallel([
            static function () use ($refillSlot, $key): string {
                $refillSlot->set('first-sibling');

                return $key->get();
            },
            static fn (): array => [$refillSlot->get(), $key->get()],
        ], maxInFlight: 1));
        $r['refill_inherits_caller'] = $settled($refill[1]);

        /** A user-created `\Fiber` is not a scheduled fiber: nothing is bound there. */
        $r['raw_fiber'] = $key->with('bound-here', static function () use ($key): mixed {
            $fiber = new \Fiber(static function () use ($key): array {
                try {
                    $key->get();
                    $refused = false;
                } catch (Unbound) {
                    $refused = true;
                }

                return [$key->bound(), $key->find(), $refused];
            });
            $fiber->start();

            return $fiber->getReturn();
        });

        /** An `onReap` hook runs in the reaped fiber, so it sees the spawn-time record. */
        $reapSeen = null;
        $c->parallel([
            static function (Context $x) use ($key, &$reapSeen): void {
                $key->with('reap-time', static function () use ($x, $key, &$reapSeen): void {
                    $x->spawn(static function (Context $y) use ($key, &$reapSeen): void {
                        $y->onReap(static function () use ($key, &$reapSeen): void {
                            $reapSeen = $key->find();
                        });
                    });
                });
            },
        ]);
        $r['on_reap_sees_spawn_time'] = $reapSeen;
    });

    return $r;
};

$expected = [
    'nested' => ['outer', 'inner', 'outer'],
    'nested_after' => false,
    'returns_body_value' => 'body',
    'throw_inner_restored' => 'x',
    'throw_same_object' => true,
    'throw_outer_restored' => false,
    'park_survives' => 'a',
    'sibling_sees' => null,
    'parent_after_extent' => [false, false, false],
    'inherit_snapshot_isolate_child' => ['spawn-time', 'snap-time', false],
    'isolate_key_own_fiber' => 'i',
    'find_unbound' => null,
    'get_unbound' => 'refused',
    'isolate_slot_fresh_object' => true,
    'isolate_slot_factory_calls' => 2,
    'isolate_slot_child' => 'init',
    'isolate_slot_parent_after' => 'parent',
    'snapshot_slot_untouched_child' => 'init',
    'snapshot_slot_child' => 'parent',
    'snapshot_slot_parent_after' => 'parent',
    'inherit_slot_early_child' => 'early-child',
    'inherit_slot_parent_untouched' => 'init',
    'inherit_slot_child_sees' => 'parent',
    'inherit_slot_parent_sees_child' => 'child',
    'refill_inherits_caller' => ['caller', 'caller-key'],
    'raw_fiber' => [false, null, true],
    'on_reap_sees_spawn_time' => 'reap-time',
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

/** Outside any scheduled fiber: before a run, nothing is bound and every binding read refuses. */
$outsideKey = new Key(Inheritance::Inherit);
$outsideSlot = new Slot(static fn (): int => 0, Inheritance::Isolate);
$refuses = static function (callable $call): bool {
    try {
        $call();
    } catch (Unbound) {
        return true;
    }

    return false;
};
$assert($outsideKey->bound() === false, 'outside a fiber: bound() is false');
$assert($outsideKey->find() === null, 'outside a fiber: find() is null');
$assert($refuses(static fn (): mixed => $outsideKey->get()), 'outside a fiber: get() refuses');
$assert($refuses(static fn (): mixed => $outsideKey->with(1, static fn (): int => 1)), 'outside a fiber: with() refuses');
$assert($refuses(static fn (): mixed => $outsideSlot->get()), 'outside a fiber: Slot::get() refuses');
$assert($refuses(static fn () => $outsideSlot->set(1)), 'outside a fiber: Slot::set() refuses');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
