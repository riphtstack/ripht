<?php

declare(strict_types=1);

/**
 * `Context::shielded(callable $work, float $grace)`: a unit that a cancel above it never reaches,
 * bounded only by its own grace.
 *
 *   1) parent_cancelled_runs_to_completion — a cancelled parent's shield runs and returns the value
 *   2) grace_expiry_throws_grace — the grace runs out: the unit sees `Grace`, `shielded` throws it;
 *      also when it runs out while the frame awaits a spawned child after the unit returned
 *   3) children_inherit_the_shield — `parallel`/`spawn` under the unit ignore the outer cancel, are
 *      bounded by the grace, and `shielded` returns only after a spawned child finished
 *   4) nested_shield_is_capped — a nested shield's longer grace is capped by the enclosing one; a
 *      shorter one expires alone; a nested shield ignores a deadline taken inside the enclosing one
 *   5) outside_a_scheduled_fiber_refuses — after `run`, in a user-created `\Fiber`, and in the root's
 *      teardown, `shielded` throws `Unbound`
 *   6) carried_resolves_inside — `carried()` reads through the shield; a deadline taken inside a
 *      shield tighter than the grace reads as `Deadline`, a looser one as `Grace`
 *   7) bad_grace_refuses — 0, negative, INF and NAN throw `ClockRefused`
 *   8) the deterministic and the real runtime give identical results
 *   plus: a shield inside an `onReap` hook of a cancelled or deadlined framed unit runs to completion,
 *   a root interrupt does not reach a running shield, and a unit's throw is rethrown as the same object.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/shielded.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Local\Unbound;
use Ripht\Outcome\Cancelled;
use Ripht\Runtime\CancelSignal;
use Ripht\Runtime\ClockRefused;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** A completion as a comparable value: the value, or the cancel cause's name, or the class that threw. */
$settled = static fn (Completion $c): mixed => match (true) {
    $c->ok => $c->value(),
    $c instanceof Cancelled => 'cancelled:' . $c->cause->name,
    default => 'failed:' . $c->err(),
};

/** The cause name of the `CancelSignal` `$call` throws, or what it returned. */
$causeOf = static function (\Closure $call): mixed {
    try {
        return $call();
    } catch (CancelSignal $signal) {
        return 'signal:' . $signal->cause->name;
    }
};

/** @return array<string, mixed> */
$scenario = static function (Runtime $runtime) use ($settled, $causeOf): array {
    $r = [];

    $runtime->run(static function (Context $c) use ($settled, $causeOf, &$r): void {
        $cancelled = $c->child();
        $cancelled->cancel();
        $r['parent_cancelled_runs_to_completion'] = $cancelled->shielded(static function (Context $s): array {
            $s->checkpoint();
            Time::sleep(0.05);
            $s->checkpoint();

            return ['value', $s->cancelled()];
        }, 1.0);

        $saw = null;
        $r['grace_expiry_throws_grace'] = [
            $causeOf(static function () use ($cancelled, &$saw): mixed {
                return $cancelled->shielded(static function (Context $s) use (&$saw): never {
                    try {
                        Time::sleep(5.0);
                    } catch (CancelSignal $signal) {
                        $saw = $signal->cause->name;
                        throw $signal;
                    }
                    throw new \LogicException('the grace did not end the sleep');
                }, 0.05);
            }),
        ];
        $r['grace_expiry_throws_grace'][] = $saw;

        $children = null;
        $thrown = $causeOf(static function () use ($cancelled, $settled, &$children): mixed {
            return $cancelled->shielded(static function (Context $s) use ($settled, &$children): void {
            $results = $s->parallel([
                static function (Context $y): array {
                    Time::sleep(0.02);

                    return ['kid', $y->cancelled()];
                },
                static function (Context $y): never {
                    Time::sleep(5.0);
                    throw new \LogicException('the grace did not bound the child');
                },
            ]);

            $children = array_map($settled, $results);
            }, 0.1);
        });
        $r['children_inherit_the_shield'] = [$children, $thrown];

        $spawnDone = false;
        $r['spawned_child_awaited'] = [
            $cancelled->shielded(static function (Context $s) use (&$spawnDone): string {
                $s->spawn(static function (Context $y) use (&$spawnDone): void {
                    Time::sleep(0.03);
                    $spawnDone = !$y->cancelled();
                });

                return 'body';
            }, 1.0),
        ];
        $r['spawned_child_awaited'][] = $spawnDone;

        $nested = null;
        $outer = $causeOf(static function () use ($c, $causeOf, &$nested): mixed {
            return $c->shielded(static function (Context $s) use ($causeOf, &$nested): void {
            $capped = null;
            $inner = $causeOf(static function () use ($s, &$capped): mixed {
                return $s->shielded(static function (Context $t) use (&$capped): never {
                    $capped = $t->remaining() <= 0.1;
                    Time::sleep(5.0);
                    throw new \LogicException('the enclosing grace did not cap the nested one');
                }, 10.0);
            });

            $nested = [$inner, $capped];
            }, 0.1);
        });
        $r['nested_shield_is_capped'] = [$nested, $outer];

        $r['nested_shorter_grace_expires_alone'] = $c->shielded(static function (Context $s) use ($causeOf): array {
            $inner = $causeOf(static fn (): mixed => $s->shielded(static function (Context $t): never {
                Time::sleep(5.0);
                throw new \LogicException('the nested grace did not end the sleep');
            }, 0.02));

            return [$inner, $s->cancelled()];
        }, 1.0);

        $r['nested_ignores_an_inner_deadline'] = $c->shielded(static function (Context $s): array {
            $tight = $s->withDeadline(0.01);

            return $tight->shielded(static function (Context $t): array {
                Time::sleep(0.05);

                return ['past-deadline', $t->cancelled()];
            }, 0.5);
        }, 1.0);

        $r['grace_expires_awaiting_children'] = $causeOf(static fn (): mixed => $c->shielded(static function (Context $s): string {
            $s->spawn(static function (): void {
                Time::sleep(5.0);
            });

            return 'value';
        }, 0.05));

        $looser = null;
        $r['looser_inner_deadline_reads_grace'] = [$causeOf(static function () use ($c, $settled, &$looser): mixed {
            return $c->shielded(static function (Context $s) use ($settled, &$looser): void {
                $looser = array_map($settled, $s->withDeadline(10.0)->parallel([
                    static function (Context $y): never {
                        Time::sleep(5.0);
                        throw new \LogicException('the grace did not end the sleep');
                    },
                ]));
            }, 0.05);
        })];
        $r['looser_inner_deadline_reads_grace'][] = $looser;

        $r['inner_deadline_reads_deadline'] = $c->shielded(
            static fn (Context $s): array => array_map($settled, $s->withDeadline(0.01)->parallel([
                static function (Context $y): never {
                    Time::sleep(5.0);
                    throw new \LogicException('the inner deadline did not end the sleep');
                },
            ])),
            1.0,
        );

        $r['carried_resolves_inside'] = $c->withCarried('env')->shielded(
            static fn (Context $s): mixed => $s->carried(),
            1.0,
        );

        $refusals = [];
        foreach (['zero' => 0.0, 'negative' => -1.0, 'inf' => INF, 'nan' => NAN] as $name => $grace) {
            try {
                $c->shielded(static fn (): string => 'ran', $grace);
                $refusals[$name] = 'accepted';
            } catch (ClockRefused) {
                $refusals[$name] = 'refused';
            }
        }
        $r['bad_grace_refuses'] = $refusals;

        $userFiber = new \Fiber(static function () use ($c): string {
            try {
                $c->shielded(static fn (): string => 'ran', 1.0);
            } catch (Unbound) {
                return 'unbound';
            }

            return 'ran';
        });
        $userFiber->start();
        $r['user_fiber_refuses'] = $userFiber->getReturn();

        $reaped = [];
        $flushOnReap = static function (Context $x, string $key) use (&$reaped): void {
            $x->onReap(static function (Completion $done) use ($x, $key, &$reaped): void {
                $reaped[$key] = [
                    $done instanceof Cancelled ? $done->cause->name : null,
                    $x->shielded(static function (Context $s): string {
                        Time::sleep(0.02);

                        return 'flushed';
                    }, 1.0),
                ];
            });
        };
        $r['on_reap_shield'] = array_map($settled, [
            ...$c->parallel([static function (Context $x) use ($flushOnReap): never {
                $flushOnReap($x, 'cancelled');
                $x->cancel();
                Time::sleep(5.0);
                throw new \LogicException('the cancel did not end the sleep');
            }]),
            ...$c->withDeadline(0.01)->parallel([static function (Context $x) use ($flushOnReap): never {
                $flushOnReap($x, 'deadlined');
                Time::sleep(5.0);
                throw new \LogicException('the deadline did not end the sleep');
            }]),
        ]);
        ksort($reaped);
        $r['on_reap_shield_ran'] = $reaped;

        $error = new \RuntimeException('unit failed');
        try {
            $c->shielded(static fn (): never => throw $error, 1.0);
            $r['rethrows_the_same_object'] = false;
        } catch (\RuntimeException $caught) {
            $r['rethrows_the_same_object'] = $caught === $error;
        }

        $interrupted = $c->child();
        $c->spawn(static function () use ($interrupted): void {
            Time::sleep(0.01);
            $interrupted->interrupt();
        });
        $r['interrupt_does_not_reach'] = [
            $interrupted->shielded(static function (Context $s): string {
                Time::sleep(0.05);

                return 'finished';
            }, 1.0),
            $causeOf(static function () use ($interrupted): string {
                $interrupted->checkpoint();

                return 'live';
            }),
        ];

        $c->onReap(static function () use ($c, &$r): void {
            try {
                $c->shielded(static fn (): string => 'ran', 1.0);
                $r['root_teardown_refuses'] = 'ran';
            } catch (Unbound) {
                $r['root_teardown_refuses'] = 'unbound';
            }
        });
        $r['kept'] = $c;
    });

    $kept = $r['kept'];
    unset($r['kept']);
    try {
        $kept->shielded(static fn (): string => 'ran', 1.0);
        $r['after_run_refuses'] = 'ran';
    } catch (Unbound) {
        $r['after_run_refuses'] = 'unbound';
    }

    return $r;
};

$expected = [
    'parent_cancelled_runs_to_completion' => ['value', false],
    'grace_expiry_throws_grace' => ['signal:Grace', 'Grace'],
    'children_inherit_the_shield' => [[['kid', false], 'cancelled:Grace'], 'signal:Grace'],
    'spawned_child_awaited' => ['body', true],
    'nested_shield_is_capped' => [['signal:Grace', true], 'signal:Grace'],
    'nested_shorter_grace_expires_alone' => ['signal:Grace', false],
    'nested_ignores_an_inner_deadline' => ['past-deadline', false],
    'grace_expires_awaiting_children' => 'signal:Grace',
    'looser_inner_deadline_reads_grace' => ['signal:Grace', ['cancelled:Grace']],
    'inner_deadline_reads_deadline' => ['cancelled:Deadline'],
    'carried_resolves_inside' => 'env',
    'bad_grace_refuses' => ['zero' => 'refused', 'negative' => 'refused', 'inf' => 'refused', 'nan' => 'refused'],
    'user_fiber_refuses' => 'unbound',
    'on_reap_shield' => ['cancelled:Explicit', 'cancelled:Deadline'],
    'on_reap_shield_ran' => ['cancelled' => ['Explicit', 'flushed'], 'deadlined' => ['Deadline', 'flushed']],
    'rethrows_the_same_object' => true,
    'interrupt_does_not_reach' => ['finished', 'signal:Interrupt'],
    'root_teardown_refuses' => 'unbound',
    'after_run_refuses' => 'unbound',
];

$modes = [];
foreach (['deterministic' => Runtime::deterministic(...), 'real' => static fn (): Runtime => new Runtime()] as $mode => $make) {
    try {
        $modes[$mode] = $scenario($make());
    } catch (\Throwable $error) {
        $modes[$mode] = [];
        $failures[] = "{$mode}: threw " . $error::class . ": {$error->getMessage()}";
    }
}
foreach ($modes as $mode => $results) {
    foreach ($expected as $label => $want) {
        $got = $results[$label] ?? null;
        $assert(
            array_key_exists($label, $results) && $got === $want,
            "{$mode}: {$label} (got " . json_encode($got) . ')',
        );
    }
}
$assert($modes['deterministic'] === $modes['real'], 'deterministic and real runtimes give identical results');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
