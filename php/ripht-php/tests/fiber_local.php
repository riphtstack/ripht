<?php

declare(strict_types=1);

/**
 * Fiber-local storage (`Ripht\Local`): an instance bound by `bound()` shadows and restores,
 * survives a park, and is invisible to a concurrent sibling; `unbound()` (both traits) hides a binding for
 * its extent and restores it; a `Shared` class stays bound in a spawned fiber, the same object
 * on both sides, while an `Unshared` class starts unbound there; an abstract base using the
 * trait gives all its subclasses one binding; a `parallel` refill inherits from the caller,
 * not from the sibling that launched it; `Scheduler::isolated()` hides every binding for its
 * extent; outside a scheduled fiber (before `run`, inside a user-created `\Fiber`) `current()`,
 * `bound()` and `unbound()` all refuse. Every case runs under the deterministic and the real
 * runtime, and the two result sets must be identical.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/fiber_local.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\Local\Delegate;
use Ripht\Fixtures\Local\Principal;
use Ripht\Fixtures\Local\RequestId;
use Ripht\Fixtures\Local\Service;
use Ripht\Fixtures\Local\Tracker;
use Ripht\Fixtures\Local\Trail;
use Ripht\Fixtures\Local\User;
use Ripht\Local\Unbound;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** @return array<string, mixed> */
$scenario = static function (Runtime $runtime): array {
    $r = [];
    $settled = static fn (Completion $c): mixed => $c->ok ? $c->value() : 'unsettled: ' . $c->err();
    $id = static fn (): ?string => RequestId::current()?->value;

    $runtime->run(static function (Context $c) use ($settled, $id, &$r): void {
        /** Nesting shadows, and each extent restores what it found. */
        $r['nested'] = new RequestId('outer')->bound(static fn (): array => [
            $id(),
            new RequestId('inner')->bound($id),
            $id(),
        ]);
        $r['nested_after'] = $id();
        $r['returns_body_value'] = new RequestId('r')->bound(static fn (): string => 'body');

        /** A throw leaves `bound()` unchanged, and every extent it crosses restores. */
        $error = new \RuntimeException('boom');
        try {
            new RequestId('x')->bound(static function () use ($id, $error, &$r): void {
                try {
                    new RequestId('y')->bound(static fn (): never => throw $error);
                } catch (\RuntimeException) {
                    $r['throw_inner_restored'] = $id();
                }
                new RequestId('y')->bound(static fn (): never => throw $error);
            });
        } catch (\Throwable $caught) {
            $r['throw_same_object'] = $caught === $error;
        }
        $r['throw_outer_restored'] = $id();

        /** `unbound()` hides the binding for its extent and restores it, after a throw too. */
        $r['unbound'] = new RequestId('hidden')->bound(static function () use ($id): array {
            $inside = RequestId::unbound(static fn (): array => [
                $id(),
                new RequestId('rebound')->bound($id),
                $id(),
            ]);
            try {
                RequestId::unbound(static fn (): never => throw new \RuntimeException('hidden throw'));
            } catch (\RuntimeException) {
            }

            return [...$inside, $id()];
        });
        $r['unbound_with_nothing_bound'] = [RequestId::unbound($id), $id()];

        /** `Unshared::unbound()` hides its binding for the extent and restores it, after a throw too. */
        $r['unshared_unbound'] = new Tracker()->bound(static function (): array {
            $outer = Tracker::current();
            $inside = Tracker::unbound(static fn (): array => [
                Tracker::current() === null,
                new Tracker()->bound(static fn (): bool => Tracker::current() instanceof Tracker),
                Tracker::current() === null,
            ]);
            try {
                Tracker::unbound(static fn (): never => throw new \RuntimeException('hidden throw'));
            } catch (\RuntimeException) {
            }

            return [...$inside, Tracker::current() === $outer];
        });

        /** A binding survives a park; the sibling running meanwhile never sees it. */
        $park = $c->parallel([
            static fn (): mixed => new RequestId('a')->bound(static function () use ($id): ?string {
                Time::sleep(0.001);

                return $id();
            }),
            $id,
        ]);
        $r['park_survives'] = $settled($park[0]);
        $r['sibling_sees'] = $settled($park[1]);

        /** A spawned fiber keeps the spawn-time `Shared` binding after the parent's extent ended; `Unshared` starts unbound. */
        $spawned = [];
        $c->parallel([
            static function (Context $x) use ($id, &$spawned, &$r): void {
                $spawn = static function () use ($x, $id, &$spawned): void {
                    $x->spawn(static function () use ($id, &$spawned): void {
                        Time::sleep(0.001);
                        $spawned = [$id(), Tracker::current()];
                    });
                };
                new RequestId('spawn-time')->bound(static fn (): mixed => new Tracker()->bound($spawn));
                $r['parent_after_extent'] = [$id(), Tracker::current()];
            },
        ]);
        $r['shared_unshared_child'] = $spawned;
        $r['unshared_own_fiber'] = new Tracker()->bound(static fn (): bool => Tracker::current() instanceof Tracker);
        $r['current_unbound'] = [$id(), Tracker::current()];

        /** A mutable `Shared` instance is one object in parent and child: each sees the other's writes. */
        $trail = new Trail();
        $r['shared_mutable'] = $trail->bound(static function () use ($c, $trail, $settled): array {
            $trail->add('parent-before');
            $child = $settled($c->parallel([static function (): array {
                $seen = Trail::current();
                $seen?->add('child');

                return [$seen?->entries, $seen === Trail::current()];
            }])[0]);
            $trail->add('parent-after');

            return [$child, Trail::current() === $trail, $trail->entries];
        });

        /** An `Unshared` instance never reaches a child; the child's own binding never reaches the parent. */
        $tracker = new Tracker();
        $r['unshared_mutable'] = $tracker->bound(static function () use ($c, $tracker, $settled): array {
            $tracker->add('parent');
            $child = $settled($c->parallel([static function (): array {
                $before = Tracker::current();
                $own = new Tracker();
                $own->bound(static fn (): null => Tracker::current()?->add('child'));

                return [$before, $own->entries];
            }])[0]);

            return [$child, Tracker::current() === $tracker, $tracker->entries];
        });

        /** An abstract base using the trait gives its subclasses one binding: any subclass shadows any other. */
        $name = static fn (?Principal $p): ?string => $p === null ? null : $p::class . ':' . $p->name;
        $r['one_binding_per_base'] = new User('ada')->bound(static fn (): array => [
            $name(Principal::current()),
            $name(User::current()),
            $name(Service::current()),
            new Service('billing')->bound(static fn (): array => [$name(User::current()), $name(Principal::current())]),
            $name(Service::current()),
        ]);
        $r['one_binding_per_base_after'] = $name(Principal::current());

        /** A subclass that uses the trait again has its own key: both bindings stand side by side. */
        $r['reused_trait_own_key'] = new User('ada')->bound(static fn (): array => new Delegate('ops')->bound(static fn (): array => [
            $name(Principal::current()),
            $name(Delegate::current()),
        ]));

        /** A refill launched from a completing sibling inherits the caller's record. */
        $refill = new RequestId('caller-key')->bound(static fn (): array => $c->parallel([
            static fn (): ?string => new RequestId('first-sibling')->bound($id),
            $id,
        ], maxInFlight: 1));
        $r['refill_inherits_caller'] = [$settled($refill[0]), $settled($refill[1])];

        /** `Scheduler::isolated()` hides every binding for its extent, from spawned fibers too, then restores. */
        $r['isolated'] = new RequestId('outer')->bound(static fn (): array => new Tracker()->bound(static function () use ($c, $id, $settled): array {
            $inside = Scheduler::current()->isolated(static fn (): array => [
                $id(),
                Tracker::current(),
                $settled($c->parallel([$id])[0]),
                new RequestId('in-isolated')->bound($id),
            ]);

            return [...$inside, $id(), Tracker::current() instanceof Tracker];
        }));

        /** A user-created `\Fiber` is not a scheduled fiber: every fiber-local call refuses there. */
        $r['raw_fiber'] = new RequestId('bound-here')->bound(static function (): array {
            $fiber = new \Fiber(static function (): array {
                $refuses = static function (\Closure $call): bool {
                    try {
                        $call();
                    } catch (Unbound) {
                        return true;
                    }

                    return false;
                };

                return [
                    $refuses(static fn (): ?RequestId => RequestId::current()),
                    $refuses(static fn (): mixed => new RequestId('x')->bound(static fn (): null => null)),
                    $refuses(static fn (): mixed => RequestId::unbound(static fn (): null => null)),
                ];
            });
            $fiber->start();

            return $fiber->getReturn();
        });

        /** An `onReap` hook runs in the reaped fiber, so it sees the spawn-time record. */
        $reapSeen = null;
        $c->parallel([
            static function (Context $x) use ($id, &$reapSeen): void {
                new RequestId('reap-time')->bound(static function () use ($x, $id, &$reapSeen): void {
                    $x->spawn(static function (Context $y) use ($id, &$reapSeen): void {
                        $y->onReap(static function () use ($id, &$reapSeen): void {
                            $reapSeen = $id();
                        });
                    });
                });
            },
        ]);
        $r['on_reap_sees_spawn_time'] = $reapSeen;
    });

    return $r;
};

$user = 'Ripht\Fixtures\Local\User:ada';
$service = 'Ripht\Fixtures\Local\Service:billing';
$expected = [
    'reused_trait_own_key' => ['Ripht\\Fixtures\\Local\\User:ada', 'Ripht\\Fixtures\\Local\\Delegate:ops'],
    'nested' => ['outer', 'inner', 'outer'],
    'nested_after' => null,
    'returns_body_value' => 'body',
    'throw_inner_restored' => 'x',
    'throw_same_object' => true,
    'throw_outer_restored' => null,
    'unbound' => [null, 'rebound', null, 'hidden'],
    'unbound_with_nothing_bound' => [null, null],
    'unshared_unbound' => [true, true, true, true],
    'park_survives' => 'a',
    'sibling_sees' => null,
    'parent_after_extent' => [null, null],
    'shared_unshared_child' => ['spawn-time', null],
    'unshared_own_fiber' => true,
    'current_unbound' => [null, null],
    'shared_mutable' => [[['parent-before', 'child'], true], true, ['parent-before', 'child', 'parent-after']],
    'unshared_mutable' => [[null, ['child']], true, ['parent']],
    'one_binding_per_base' => [$user, $user, $user, [$service, $service], $user],
    'one_binding_per_base_after' => null,
    'refill_inherits_caller' => ['first-sibling', 'caller-key'],
    'isolated' => [null, null, null, 'in-isolated', 'outer', true],
    'raw_fiber' => [true, true, true],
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

/** Outside any scheduled fiber: before a run, `current()`, `bound()` and `unbound()` all refuse, for both traits. */
$refuses = static function (\Closure $call): bool {
    try {
        $call();
    } catch (Unbound) {
        return true;
    }

    return false;
};
$assert($refuses(static fn (): ?RequestId => RequestId::current()), 'outside a fiber: Shared current() refuses');
$assert($refuses(static fn (): mixed => new RequestId('x')->bound(static fn (): int => 1)), 'outside a fiber: Shared bound() refuses');
$assert($refuses(static fn (): mixed => RequestId::unbound(static fn (): int => 1)), 'outside a fiber: Shared unbound() refuses');
$assert($refuses(static fn (): ?Tracker => Tracker::current()), 'outside a fiber: Unshared current() refuses');
$assert($refuses(static fn (): mixed => new Tracker()->bound(static fn (): int => 1)), 'outside a fiber: Unshared bound() refuses');
$assert($refuses(static fn (): mixed => Tracker::unbound(static fn (): int => 1)), 'outside a fiber: Unshared unbound() refuses');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
