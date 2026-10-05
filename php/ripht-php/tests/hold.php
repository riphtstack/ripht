<?php

declare(strict_types=1);

/**
 * `Context::awaitCancel(): never`, the explicit daemon hold: park until this context is
 * cancelled, ending only on a cancel (explicit, an ancestor's, a deadline) or on a signal
 * frame from the live signal watch, and never on a timer.
 *
 * Frames are injected through a reactor socket pair, so every case runs on the test host,
 * which registers no `signals` endpoint:
 *   1) release_by_a_signal_frame                — a frame written 50 ms in releases the hold with Terminate
 *   2) release_by_cancel_from_another_fiber     — `cancel()` on the held context releases it with Explicit
 *   3) frame_written_before_the_hold            — a frame already waiting wins at the first wait
 *   4) frame_written_between_park_and_block     — a ready sibling writes it after the hold registered
 *   5) cancel_between_park_and_block            — a ready sibling cancels the held context
 *   6) already_cancelled_never_parks            — own cancel, an ancestor's cancel, an elapsed deadline
 *   7) a_second_hold_on_a_cancelled_context     — a swallowed signal does not make the next hold park
 *   8) no_wake_source_faults_instead_of_hanging — no watch, no timer, no deadline: HostFault
 *   9) deadline_releases_a_hold                 — under a live watch (real clock) and without one
 *  10) deterministic_deadline_and_cancel        — virtual clock jumps, no real wait
 *  11) many_holds_in_one_tree                   — every hold releases with the one cause
 *  12) hold_in_a_child_of_a_cancelled_parent    — ParentCancel
 *  13) hold_inside_parallel_and_spawn           — settles Cancelled, onReap runs once
 *  14) hold_leaves_other_fibers_alone           — the same program, with and without a hold, runs identically
 *  15) hold_beside_a_blocked_receive            — the watch counts for the hold only, never a plain receive
 *  16) a_plain_receive_is_still_a_deadlock      — the watch never turns an unwakeable receive into a hang
 *  17) control_signals_are_errors               — CancelSignal is an \Error, `catch (\Exception)` never swallows it
 *  18) the_return_type_is_never                 — reflection and the contract agree
 *  19) a_hold_is_not_a_heartbeat                — loop waits stay O(1), not O(time)
 *  20) idle_hook_fires_once_beside_a_hold       — an installed idle hook does not turn the hold into a poll
 *  21) deterministic_scheduler_ignores_the_watch — a watch on the virtual clock is no wake source for a hold
 *  22) release_order_follows_the_wake_order    — timers release before holds when one cancel reaches both
 *  23) watch_end_of_stream_faults_the_hold     — the host ending the watch leaves a hold nothing can end
 *  24) an_unbounded_hold_blocks_without_a_timeout — a timer's wait is bounded, the hold's own wait has no timeout
 *  25) hold_ends_at_the_deadline_of_the_fibers_context — a hold on the root, held by a fiber under a deadline
 *  26) half_close_ends_the_watch_like_a_close — write+shutdown and shutdown alone fault the hold as a close does
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   tests/bin/test-host tests/hold.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context as ContextContract;
use Ripht\Offload;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\HostFault;
use Ripht\Runtime\CancelSignal;
use Ripht\Runtime\Context;
use Ripht\Runtime\Frame;
use Ripht\Runtime\Idle;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

/**
 * Each case announces itself on stderr. A case that hangs ends the stage at its timeout, and the
 * runner prints the tail of stderr, so the last `case <name>` line names the case that did not end.
 */
$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$frame = static fn (string $signal): string => Frame::encode(
    json_encode(['kind' => 'signal', 'signal' => $signal], JSON_THROW_ON_ERROR),
);

/**
 * Watch a fresh socket pair on the running scheduler, cancelling `$target` with each
 * observed cause. Returns the write end the case injects frames through.
 */
$watch = static function (Context $target): int {
    $scheduler = Scheduler::current();
    $pair = $scheduler->pipe();
    $scheduler->watchSignals($pair['read'], static function (CancelCause $cause) use ($target): void {
        $target->cancelWith($cause);
    });

    return $pair['write'];
};

/** Run a case whose root is cancelled by a frame; return the cause `run()` rethrows. */
$causeOf = static function (callable $main, ?Runtime $runtime = null): ?CancelCause {
    try {
        ($runtime ?? new Runtime())->run($main);
    } catch (CancelSignal $signal) {
        return $signal->cause;
    }

    return null;
};

/** The cause a hold on `$context` ends with, or null when it returned (it must not). */
$held = static function (ContextContract $context): ?CancelCause {
    try {
        $context->awaitCancel();
    } catch (CancelSignal $signal) {
        return $signal->cause;
    }

    return null;
};

$case = 'release_by_a_signal_frame';
fwrite(STDERR, "case {$case}\n");
try {
    $t0 = hrtime(true);
    $cause = $causeOf(static function (ContextContract $c) use ($watch, $frame): void {
        assert($c instanceof Context);
        $write = $watch($c);
        $c->spawn(static function () use ($write, $frame): void {
            Time::sleep(0.05);
            Scheduler::current()->fdWrite($write, $frame('terminate'));
        });
        $c->awaitCancel();
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($cause === CancelCause::Terminate, "{$case}: run() rethrows CancelSignal(Terminate) (got " . ($cause?->name ?? 'none') . ')');
    $assert($elapsedMs < 1_000.0, "{$case}: the hold released on the frame (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'release_by_cancel_from_another_fiber';
fwrite(STDERR, "case {$case}\n");
try {
    $seen = null;
    $causeOf(static function (ContextContract $c) use ($held, &$seen): void {
        $target = $c->child();
        $c->spawn(static function () use ($target): void {
            Time::sleep(0.02);
            $target->cancel();
        });
        $seen = $held($target);
    });
    $assert($seen === CancelCause::Explicit, "{$case}: the hold on the derived scope released with Explicit (got " . ($seen?->name ?? 'none') . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'frame_written_before_the_hold';
fwrite(STDERR, "case {$case}\n");
try {
    $t0 = hrtime(true);
    $cause = $causeOf(static function (ContextContract $c) use ($watch, $frame): void {
        assert($c instanceof Context);
        $write = $watch($c);
        Scheduler::current()->fdWrite($write, $frame('interrupt'));
        $c->awaitCancel();
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($cause === CancelCause::Interrupt, "{$case}: the waiting frame released the hold with Interrupt (got " . ($cause?->name ?? 'none') . ')');
    $assert($elapsedMs < 1_000.0, "{$case}: no wait was needed (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'frame_written_between_park_and_block';
fwrite(STDERR, "case {$case}\n");
try {
    $cause = $causeOf(static function (ContextContract $c) use ($watch, $frame): void {
        assert($c instanceof Context);
        $write = $watch($c);
        /** Ready, not started: it runs after the hold registered and before the loop first blocks. */
        $c->spawn(static function () use ($write, $frame): void {
            Scheduler::current()->fdWrite($write, $frame('terminate'));
        });
        $c->awaitCancel();
    });
    $assert($cause === CancelCause::Terminate, "{$case}: the frame written after registration released the hold (got " . ($cause?->name ?? 'none') . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'cancel_between_park_and_block';
fwrite(STDERR, "case {$case}\n");
try {
    $t0 = hrtime(true);
    $seen = null;
    $causeOf(static function (ContextContract $c) use ($watch, $held, &$seen): void {
        assert($c instanceof Context);
        $watch($c);
        $target = $c->child();
        $c->spawn(static function () use ($target): void {
            $target->cancel();
        });
        $seen = $held($target);
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($seen === CancelCause::Explicit, "{$case}: the cancel after registration released the hold (got " . ($seen?->name ?? 'none') . ')');
    $assert($elapsedMs < 1_000.0, "{$case}: the loop did not block past the cancel (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'already_cancelled_never_parks';
fwrite(STDERR, "case {$case}\n");
try {
    $causes = [];
    $waits = null;
    $siblingRan = null;
    new Runtime()->run(static function (ContextContract $c) use ($held, &$causes, &$waits, &$siblingRan): void {
        $before = Scheduler::current()->diagnostics()->waits;
        $ran = false;
        $c->spawn(static function () use (&$ran): void {
            $ran = true;
        });
        $own = $c->child();
        $own->cancel();
        $causes['own'] = $held($own);
        $siblingRan = $ran;

        $parent = $c->child();
        $nested = $parent->child();
        $parent->cancel();
        $causes['ancestor'] = $held($nested);

        $causes['deadline'] = $held($c->withDeadline(0.0));
        $waits = Scheduler::current()->diagnostics()->waits - $before;
    });
    $assert($causes['own'] === CancelCause::Explicit, "{$case}: own cancel reads Explicit (got " . ($causes['own']?->name ?? 'none') . ')');
    $assert($causes['ancestor'] === CancelCause::ParentCancel, "{$case}: an ancestor's cancel reads ParentCancel (got " . ($causes['ancestor']?->name ?? 'none') . ')');
    $assert($causes['deadline'] === CancelCause::Deadline, "{$case}: an elapsed deadline reads Deadline (got " . ($causes['deadline']?->name ?? 'none') . ')');
    $assert($waits === 0, "{$case}: no hold reached the loop (waits {$waits})");
    $assert($siblingRan === false, "{$case}: the throw came before any other fiber ran (the caller never suspended)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'a_second_hold_on_a_cancelled_context';
fwrite(STDERR, "case {$case}\n");
try {
    $second = null;
    $causeOf(static function (ContextContract $c) use (&$second): void {
        $target = $c->child();
        $c->spawn(static function () use ($target): void {
            Time::sleep(0.01);
            $target->cancel();
        });
        try {
            $target->awaitCancel();
        } catch (CancelSignal) {
            /** A caller that swallows the release and holds again must not park forever. */
        }
        try {
            $target->awaitCancel();
        } catch (CancelSignal $signal) {
            $second = $signal->cause;
        }
    });
    $assert($second === CancelCause::Explicit, "{$case}: the second hold threw at once (got " . ($second?->name ?? 'none') . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'no_wake_source_faults_instead_of_hanging';
fwrite(STDERR, "case {$case}\n");
try {
    $t0 = hrtime(true);
    $settled = new Runtime()->run(static function (ContextContract $c): array {
        return $c->parallel([static function (ContextContract $x): never {
            $x->awaitCancel();
        }]);
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert(
        ($settled[0] ?? null) instanceof HostFault && $settled[0]->reason === 'hold_unwakeable',
        "{$case}: a hold nothing can end settles HostFault(hold_unwakeable) (got " . get_debug_type($settled[0] ?? null) . ')',
    );
    $assert($elapsedMs < 1_000.0, "{$case}: the fault is immediate (elapsed {$elapsedMs} ms)");

    $det = Runtime::deterministic()->run(static function (ContextContract $c): array {
        return $c->parallel([static function (ContextContract $x): never {
            $x->awaitCancel();
        }]);
    });
    $assert(
        ($det[0] ?? null) instanceof HostFault && $det[0]->reason === 'hold_unwakeable',
        "{$case}: the deterministic runtime faults the same way (got " . get_debug_type($det[0] ?? null) . ')',
    );
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'deadline_releases_a_hold';
fwrite(STDERR, "case {$case}\n");
try {
    foreach (['with_watch' => true, 'without_watch' => false] as $name => $watching) {
        $t0 = hrtime(true);
        $seen = null;
        $causeOf(static function (ContextContract $c) use ($watch, $held, $watching, &$seen): void {
            assert($c instanceof Context);
            if ($watching) {
                $watch($c);
            }
            $seen = $held($c->withDeadline(0.1));
        });
        $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
        $assert($seen === CancelCause::Deadline, "{$case} ({$name}): released with Deadline (got " . ($seen?->name ?? 'none') . ')');
        $assert($elapsedMs >= 90.0 && $elapsedMs < 1_000.0, "{$case} ({$name}): released at the deadline, not before and not never (elapsed {$elapsedMs} ms)");
    }
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'deterministic_deadline_and_cancel';
fwrite(STDERR, "case {$case}\n");
try {
    $t0 = hrtime(true);
    $seen = [];
    $virtual = [];
    Runtime::deterministic()->run(static function (ContextContract $c) use ($held, &$seen, &$virtual): void {
        $seen['deadline'] = $held($c->withDeadline(3_600.0));
        $virtual['deadline'] = Scheduler::current()->now();

        $target = $c->child();
        $c->spawn(static function () use ($target): void {
            Time::sleep(5.0);
            $target->cancel();
        });
        $seen['cancel'] = $held($target);
        $virtual['cancel'] = Scheduler::current()->now();
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($seen['deadline'] === CancelCause::Deadline, "{$case}: Deadline (got " . ($seen['deadline']?->name ?? 'none') . ')');
    $assert($virtual['deadline'] === 3_600_000_000_000, "{$case}: the clock jumped to the deadline (now {$virtual['deadline']})");
    $assert($seen['cancel'] === CancelCause::Explicit, "{$case}: Explicit (got " . ($seen['cancel']?->name ?? 'none') . ')');
    $assert($virtual['cancel'] === 3_605_000_000_000, "{$case}: the clock jumped to the sibling's timer (now {$virtual['cancel']})");
    $assert($elapsedMs < 500.0, "{$case}: no real time passed (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'many_holds_in_one_tree';
fwrite(STDERR, "case {$case}\n");
try {
    $causes = [];
    $cause = $causeOf(static function (ContextContract $c) use ($watch, $frame, &$causes): void {
        assert($c instanceof Context);
        $write = $watch($c);
        for ($i = 0; $i < 3; $i++) {
            $c->spawn(static function (ContextContract $unit) use ($i, &$causes): void {
                try {
                    $unit->awaitCancel();
                } catch (CancelSignal $signal) {
                    $causes[$i] = $signal->cause;

                    throw $signal;
                }
            });
        }
        $c->spawn(static function () use ($write, $frame): void {
            Time::sleep(0.03);
            Scheduler::current()->fdWrite($write, $frame('terminate'));
        });
        $c->awaitCancel();
    });
    $assert($cause === CancelCause::Terminate, "{$case}: the root hold released with Terminate");
    $assert(
        count($causes) === 3 && array_unique(array_map(static fn (CancelCause $x): string => $x->name, $causes)) === ['Terminate'],
        "{$case}: all three spawned holds released with Terminate (got " . implode(',', array_map(static fn (CancelCause $x): string => $x->name, $causes)) . ')',
    );
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'hold_in_a_child_of_a_cancelled_parent';
fwrite(STDERR, "case {$case}\n");
try {
    $seen = null;
    $causeOf(static function (ContextContract $c) use ($held, &$seen): void {
        $parent = $c->child();
        $child = $parent->child();
        $c->spawn(static function () use ($parent): void {
            Time::sleep(0.02);
            $parent->cancel();
        });
        $seen = $held($child);
    });
    $assert($seen === CancelCause::ParentCancel, "{$case}: a descendant reads ParentCancel (got " . ($seen?->name ?? 'none') . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'hold_inside_parallel_and_spawn';
fwrite(STDERR, "case {$case}\n");
try {
    $reaped = 0;
    $settled = null;
    $cause = $causeOf(static function (ContextContract $c) use ($watch, $frame, &$reaped, &$settled): void {
        assert($c instanceof Context);
        $write = $watch($c);
        $c->spawn(static function (ContextContract $unit) use (&$reaped): void {
            $unit->onReap(static function () use (&$reaped): void {
                $reaped++;
            });
            $unit->awaitCancel();
        });
        $c->spawn(static function () use ($write, $frame): void {
            Time::sleep(0.03);
            Scheduler::current()->fdWrite($write, $frame('terminate'));
        });
        $settled = $c->parallel([
            static function (ContextContract $x) use (&$reaped): void {
                $x->onReap(static function () use (&$reaped): void {
                    $reaped++;
                });
                $x->awaitCancel();
            },
        ]);
    });
    $unit = is_array($settled) ? ($settled[0] ?? null) : null;
    $assert($cause === null, "{$case}: the root itself returned (got " . ($cause?->name ?? 'none') . ')');
    $assert(
        $unit instanceof Cancelled && $unit->cause === CancelCause::Terminate,
        "{$case}: the parallel unit settled Cancelled(Terminate) (got " . get_debug_type($unit) . ')',
    );
    $assert($reaped === 2, "{$case}: each unit's onReap ran exactly once (ran {$reaped})");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'hold_leaves_other_fibers_alone';
fwrite(STDERR, "case {$case}\n");
try {
    $holdEnded = null;
    $program = static function (bool $withHold) use (&$holdEnded): array {
        $log = [];
        Runtime::deterministic()->run(static function (ContextContract $c) use ($withHold, &$log, &$holdEnded): void {
            $hold = $c->child();
            if ($withHold) {
                $c->spawn(static function () use ($hold, &$holdEnded): void {
                    try {
                        $hold->awaitCancel();
                    } catch (CancelSignal $signal) {
                        $holdEnded = [$signal->cause, Scheduler::current()->now()];
                    }
                });
            }
            $step = static function (string $name, float $at) use (&$log): void {
                Time::sleep($at);
                $log[] = [$name, Scheduler::current()->now()];
            };
            foreach (['a' => 0.03, 'b' => 0.01, 'c' => 0.02, 'd' => 0.01] as $name => $at) {
                $c->spawn(static function () use ($step, $name, $at): void {
                    $step($name, $at);
                    $step("{$name}2", $at);
                });
            }
            $c->parallel([
                static function () use ($step): void {
                    $step('p1', 0.015);
                },
                static function () use ($step): void {
                    $step('p2', 0.005);
                },
            ]);
            Time::sleep(0.2);
            $hold->cancel();
        });

        return $log;
    };
    $without = $program(false);
    $with = $program(true);
    $assert($holdEnded === [CancelCause::Explicit, 215_000_000], "{$case}: the hold stayed parked until the final cancel (got " . json_encode($holdEnded) . ')');
    $assert($without !== [] && $with === $without, "{$case}: the schedule is identical with a hold parked (without " . json_encode($without) . ', with ' . json_encode($with) . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'hold_beside_a_blocked_receive';
fwrite(STDERR, "case {$case}\n");
try {
    $settled = null;
    $holdCause = null;
    $cause = $causeOf(static function (ContextContract $c) use ($watch, $frame, &$settled, &$holdCause): void {
        assert($c instanceof Context);
        $write = $watch($c);
        $c->spawn(static function () use ($write, $frame): void {
            Time::sleep(0.03);
            Scheduler::current()->fdWrite($write, $frame('terminate'));
        });
        $c->spawn(static function (ContextContract $unit) use (&$holdCause): void {
            try {
                $unit->awaitCancel();
            } catch (CancelSignal $signal) {
                $holdCause = $signal->cause;
            }
        });
        $settled = $c->parallel([static function (ContextContract $x): mixed {
            return $x->channel(0)->receive();
        }]);
    });
    $unit = is_array($settled) ? ($settled[0] ?? null) : null;
    $assert(
        $unit instanceof Cancelled && $unit->cause === CancelCause::Terminate,
        "{$case}: the receive released with Terminate, not a deadlock (got " . get_debug_type($unit) . ')',
    );
    $assert($holdCause === CancelCause::Terminate, "{$case}: the hold beside it released with Terminate (got " . ($holdCause?->name ?? 'none') . ')');
    $assert($cause === null, "{$case}: the root returned (got " . ($cause?->name ?? 'none') . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'a_plain_receive_is_still_a_deadlock';
fwrite(STDERR, "case {$case}\n");
try {
    $t0 = hrtime(true);
    $deadlock = new Runtime()->run(static function (ContextContract $c) use ($watch): array {
        assert($c instanceof Context);
        $watch($c);

        return $c->parallel([static function (ContextContract $x): mixed {
            return $x->channel(0)->receive();
        }]);
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert(
        ($deadlock[0] ?? null) instanceof HostFault && $deadlock[0]->reason === 'deadlock',
        "{$case}: the unwakeable receive settles HostFault(deadlock) beside a live watch and no hold",
    );
    $assert($elapsedMs < 1_000.0, "{$case}: detected at once (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'control_signals_are_errors';
fwrite(STDERR, "case {$case}\n");
try {
    $swallowed = false;
    $settled = null;
    new Runtime()->run(static function (ContextContract $c) use (&$swallowed, &$settled): void {
        $settled = $c->parallel([static function (ContextContract $x) use (&$swallowed): void {
            $target = $x->child();
            $x->spawn(static function () use ($target): void {
                Time::sleep(0.01);
                $target->cancel();
            });
            try {
                $target->awaitCancel();
            } catch (\Exception) {
                $swallowed = true;
            }
        }]);
    });
    $unit = is_array($settled) ? ($settled[0] ?? null) : null;
    $assert(is_subclass_of(CancelSignal::class, \Error::class), "{$case}: CancelSignal extends \\Error");
    $assert($swallowed === false, "{$case}: catch (\\Exception) did not see the release");
    $assert(
        $unit instanceof Cancelled && $unit->cause === CancelCause::Explicit,
        "{$case}: the unit settled Cancelled(Explicit) (got " . get_debug_type($unit) . ')',
    );
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'the_return_type_is_never';
fwrite(STDERR, "case {$case}\n");
try {
    foreach ([Context::class, ContextContract::class] as $class) {
        $type = new \ReflectionMethod($class, 'awaitCancel')->getReturnType();
        $assert($type instanceof \ReflectionNamedType && $type->getName() === 'never', "{$case}: {$class}::awaitCancel returns never");
    }
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'a_hold_is_not_a_heartbeat';
fwrite(STDERR, "case {$case}\n");
try {
    $waits = null;
    $cause = $causeOf(static function (ContextContract $c) use ($watch, $frame, &$waits): void {
        assert($c instanceof Context);
        $write = $watch($c);
        $c->spawn(static function () use ($write, $frame): void {
            Time::sleep(0.6);
            Scheduler::current()->fdWrite($write, $frame('terminate'));
        });
        $before = Scheduler::current()->diagnostics()->waits;
        try {
            $c->awaitCancel();
        } finally {
            $waits = Scheduler::current()->diagnostics()->waits - $before;
        }
    });
    $assert($cause === CancelCause::Terminate, "{$case}: released by the frame");
    /** The sibling's one timer and the frame: a 25 ms heartbeat would be about 24 turns, a 100 ms one about 6. */
    $assert($waits !== null && $waits >= 1 && $waits <= 3, "{$case}: 0.6 s of hold took " . var_export($waits, true) . ' loop waits (1 to 3)');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'idle_hook_fires_once_beside_a_hold';
fwrite(STDERR, "case {$case}\n");
try {
    $fired = 0;
    $waits = null;
    $causeOf(static function (ContextContract $c) use ($watch, $frame, &$waits): void {
        assert($c instanceof Context);
        $write = $watch($c);
        $c->spawn(static function () use ($write, $frame): void {
            Time::sleep(0.5);
            Scheduler::current()->fdWrite($write, $frame('terminate'));
        });
        $before = Scheduler::current()->diagnostics()->waits;
        try {
            $c->awaitCancel();
        } finally {
            $waits = Scheduler::current()->diagnostics()->waits - $before;
        }
    }, new Runtime(idle: Idle::after(0.05, static function () use (&$fired): void {
        $fired++;
    })));
    $assert($fired === 1, "{$case}: the idle hook fired once for the one idle period (fired {$fired})");
    $assert($waits !== null && $waits >= 1 && $waits <= 4, "{$case}: the hold added no polls (waits " . var_export($waits, true) . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'deterministic_scheduler_ignores_the_watch';
fwrite(STDERR, "case {$case}\n");
try {
    $t0 = hrtime(true);
    $settled = Runtime::deterministic()->run(static function (ContextContract $c) use ($watch): array {
        assert($c instanceof Context);
        $watch($c);

        return $c->parallel([static function (ContextContract $x): never {
            $x->awaitCancel();
        }]);
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert(
        ($settled[0] ?? null) instanceof HostFault && $settled[0]->reason === 'hold_unwakeable',
        "{$case}: a watch on the virtual clock is not a wake source (got " . get_debug_type($settled[0] ?? null) . ')',
    );
    $assert($elapsedMs < 1_000.0, "{$case}: the fault is immediate, the loop never blocked (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'release_order_follows_the_wake_order';
fwrite(STDERR, "case {$case}\n");
try {
    $order = [];
    $causeOf(static function (ContextContract $c) use ($watch, $frame, &$order): void {
        assert($c instanceof Context);
        $write = $watch($c);
        $c->spawn(static function (ContextContract $unit) use (&$order): void {
            try {
                $unit->awaitCancel();
            } catch (CancelSignal) {
                $order[] = 'hold';
            }
        });
        $c->spawn(static function () use (&$order): void {
            try {
                Time::sleep(30.0);
            } catch (CancelSignal) {
                $order[] = 'timer';
            }
        });
        $c->spawn(static function () use ($write, $frame): void {
            Time::sleep(0.03);
            Scheduler::current()->fdWrite($write, $frame('terminate'));
        });
        Time::sleep(0.2);
    });
    $assert($order === ['timer', 'hold'], "{$case}: the timer park released before the hold (got " . json_encode($order) . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'watch_end_of_stream_faults_the_hold';
fwrite(STDERR, "case {$case}\n");
try {
    $t0 = hrtime(true);
    $settled = new Runtime()->run(static function (ContextContract $c) use ($watch): array {
        assert($c instanceof Context);
        $write = $watch($c);
        $c->spawn(static function () use ($write): void {
            Time::sleep(0.03);
            Scheduler::current()->closeHandle($write);
        });

        return $c->parallel([static function (ContextContract $x): never {
            $x->awaitCancel();
        }]);
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert(
        ($settled[0] ?? null) instanceof HostFault && $settled[0]->reason === 'hold_unwakeable',
        "{$case}: a watch that ended leaves the hold unwakeable (got " . get_debug_type($settled[0] ?? null) . ')',
    );
    $assert($elapsedMs < 1_000.0, "{$case}: no hang (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'an_unbounded_hold_blocks_without_a_timeout';
fwrite(STDERR, "case {$case}\n");
try {
    $t0 = hrtime(true);
    $phases = null;
    $seen = null;
    $causeOf(static function (ContextContract $c) use ($watch, $held, &$phases, &$seen): void {
        assert($c instanceof Context);
        $watch($c);
        $target = $c->child();
        $start = Scheduler::current()->diagnostics();
        $mid = null;
        /** Phase 1: a 50 ms timer bounds the wait. Phase 2: a job on a Rust thread ends it, no timer is due, the poll has no bound. */
        $c->spawn(static function () use ($target, &$mid): void {
            Time::sleep(0.05);
            $mid = Scheduler::current()->diagnostics();
            Offload::call('sleep', '300');
            $target->cancel();
        });
        $seen = $held($target);
        $end = Scheduler::current()->diagnostics();
        $phases = [
            'timer' => ['unbounded' => $mid->unboundedPolls - $start->unboundedPolls, 'bounded' => $mid->boundedPolls - $start->boundedPolls],
            'thread' => ['unbounded' => $end->unboundedPolls - $mid->unboundedPolls, 'bounded' => $end->boundedPolls - $mid->boundedPolls],
            'longestBoundNs' => $end->longestPollBoundNs,
        ];
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($seen === CancelCause::Explicit, "{$case}: released by the unit's cancel (got " . ($seen?->name ?? 'none') . ')');
    $assert($elapsedMs >= 250.0 && $elapsedMs < 5_000.0, "{$case}: the hold waited for the Rust thread (elapsed {$elapsedMs} ms)");
    $assert($phases !== null && $phases['timer']['bounded'] >= 1, "{$case}: the timer's wait was a bounded poll (" . json_encode($phases) . ')');
    $assert($phases !== null && $phases['timer']['unbounded'] === 0, "{$case}: no poll was unbounded while a timer was due (" . json_encode($phases) . ')');
    $assert($phases !== null && $phases['thread']['unbounded'] >= 1, "{$case}: the hold's own wait was an unbounded poll (" . json_encode($phases) . ')');
    $assert($phases !== null && $phases['thread']['bounded'] === 0, "{$case}: no poll carried a timeout once only the thread could end it (" . json_encode($phases) . ')');
    $assert($phases !== null && $phases['longestBoundNs'] <= 100_000_000, "{$case}: no poll was bounded past the timer (" . json_encode($phases) . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'hold_ends_at_the_deadline_of_the_fibers_context';
fwrite(STDERR, "case {$case}\n");
try {
    $t0 = hrtime(true);
    $seen = null;
    $causeOf(static function (ContextContract $c) use ($watch, &$seen): void {
        assert($c instanceof Context);
        $watch($c);
        $bounded = $c->withDeadline(0.15);
        /** A watchdog, so a hold that missed the deadline fails the case at 2 s instead of hanging the stage. */
        $c->spawn(static function () use ($c): void {
            Time::sleep(2.0);
            $c->cancel();
        });
        /** The hold is on the root, which has no deadline; the fiber that holds runs under one. */
        $bounded->spawn(static function () use ($c, &$seen): void {
            try {
                $c->awaitCancel();
            } catch (CancelSignal $signal) {
                $seen = $signal->cause;
            }
        });
        $bounded->join();
        $c->cancel();
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($seen === CancelCause::Deadline, "{$case}: released with Deadline (got " . ($seen?->name ?? 'none') . ')');
    $assert($elapsedMs >= 140.0 && $elapsedMs < 2_000.0, "{$case}: at the deadline, under a live watch (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'half_close_ends_the_watch_like_a_close';
fwrite(STDERR, "case {$case}\n");
try {
    $outcomes = [];
    foreach (['close' => 0, 'write_then_half_close' => 1, 'half_close' => 2] as $way => $kind) {
        $reasons = [];
        for ($i = 0; $i < 100; $i++) {
            $settled = new Runtime()->run(static function (ContextContract $c) use ($watch, $kind): array {
                assert($c instanceof Context);
                $write = $watch($c);
                /** No watchdog timer here: a timer would itself be a wake source and hide the unwakeable fault. */
                $c->spawn(static function () use ($write, $kind): void {
                    $scheduler = Scheduler::current();
                    if ($kind === 1) {
                        /** Two bytes: a valid start of a length prefix, so the watch reads data, then the half-close. */
                        $scheduler->fdWrite($write, "\0\0");
                    }
                    if ($kind === 0) {
                        $scheduler->closeHandle($write);
                    } else {
                        $scheduler->fdShutdownWrite($write);
                    }
                });

                $settled = $c->parallel([static function (ContextContract $x): never {
                    $x->awaitCancel();
                }]);

                return $settled;
            });
            $unit = $settled[0] ?? null;
            $reasons[$unit instanceof HostFault ? $unit->reason : ($unit instanceof Cancelled ? 'Cancelled:' . $unit->cause->name : get_debug_type($unit))] = true;
        }
        $outcomes[$way] = array_keys($reasons);
    }
    foreach ($outcomes as $way => $reasons) {
        $assert($reasons === ['hold_unwakeable'], "{$case} ({$way}): the hold faults as unwakeable, 100 of 100 (got " . json_encode($reasons) . ')');
    }
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
