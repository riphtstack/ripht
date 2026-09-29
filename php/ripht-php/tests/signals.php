<?php

declare(strict_types=1);

/**
 * Signal delivery to the scheduler: a daemon watch on a readable handle that turns each
 * `{"kind":"signal","signal":"interrupt"|"terminate"}` frame into a `CancelCause`.
 *
 * Frames are injected through a reactor socket pair, so every case runs on the test host,
 * which registers no `signals` endpoint:
 *   1) signal_frame_cancels_the_root_with_interrupt — `run()` rethrows `CancelSignal(Interrupt)`
 *   2) signal_frame_cancels_the_root_with_terminate — the same for `Terminate`
 *   3) descendants_keep_the_signal_cause — a child parked under the root settles `Cancelled(Interrupt)`
 *   4) timer_only_wait_wakes_on_a_signal_frame — a 10 s timer wait wakes on a frame written 50 ms in
 *   5) blocked_only_wait_wakes_on_a_signal_frame — a fiber parked only on a channel receive
 *   6) quiet_watch_leaves_a_deadlock_a_deadlock — a live watch never turns a deadlock into a hang
 *   7) signal_watch_does_not_keep_the_loop_alive — `run()` returns with a live watch and no work
 *   8) eof_on_the_signal_handle_unwatches — the far end closing ends the watch
 *   9) no_endpoint_runs_without_signals — `tryOpen('signals')` is null and `run()` works
 *  10) interrupt_and_terminate_cross_the_fork_codec
 *  11) subscribed_frame_ends_the_subscription_wait_at_once — the ack is consumed, the watch stays
 *  12) signal_before_the_ack_still_cancels — its cause reaches the callback, the wait goes on to the ack
 *  13) signal_without_an_ack_waits_out_the_bound — the cause is dispatched and the wait runs ~250 ms
 *  14) eof_before_the_ack_unwatches — the wait ends at once and the watch is gone
 *  15) no_frame_gives_up_at_the_bound — the wait ends at ~250 ms and the watch stays live
 *  16) no_endpoint_pays_no_subscription_wait — a trivial `Runtime::run` returns in < 50 ms
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   tests/bin/test-host tests/signals.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context as ContextContract;
use Ripht\Native\Duplex as NativeDuplex;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\HostFault;
use Ripht\Runtime\CancelSignal;
use Ripht\Runtime\Context;
use Ripht\Runtime\Frame;
use Ripht\Runtime\ProcessCodec;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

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

/** Run a case whose root is cancelled by an injected frame; return the cause `run()` rethrows. */
$causeOf = static function (callable $main): ?CancelCause {
    try {
        new Runtime()->run($main);
    } catch (CancelSignal $signal) {
        return $signal->cause;
    }

    return null;
};

foreach (['interrupt' => CancelCause::Interrupt, 'terminate' => CancelCause::Terminate] as $name => $expected) {
    $case = "signal_frame_cancels_the_root_with_{$name}";
    try {
        $cause = $causeOf(static function (ContextContract $c) use ($watch, $frame, $name): void {
            assert($c instanceof Context);
            $write = $watch($c);
            Scheduler::current()->fdWrite($write, $frame($name));
            Time::sleep(10.0);
        });
        $assert($cause === $expected, "{$case}: run() rethrows CancelSignal({$expected->name}) (got " . ($cause?->name ?? 'none') . ')');
    } catch (\Throwable $error) {
        $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
    }
}

$case = 'descendants_keep_the_signal_cause';
try {
    $settled = null;
    $causeOf(static function (ContextContract $c) use ($watch, $frame, &$settled): void {
        assert($c instanceof Context);
        $write = $watch($c);
        $c->spawn(static function () use ($write, $frame): void {
            Time::sleep(0.02);
            Scheduler::current()->fdWrite($write, $frame('interrupt'));
        });
        $settled = $c->parallel([static function (ContextContract $x): void {
            Time::sleep(10.0);
        }]);
    });
    $child = is_array($settled) ? ($settled[0] ?? null) : null;
    $assert(
        $child instanceof Cancelled && $child->cause === CancelCause::Interrupt,
        "{$case}: a parked child settles Cancelled(Interrupt) (got " . get_debug_type($child) . ')',
    );
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'timer_only_wait_wakes_on_a_signal_frame';
try {
    $t0 = hrtime(true);
    $cause = $causeOf(static function (ContextContract $c) use ($watch, $frame): void {
        assert($c instanceof Context);
        $write = $watch($c);
        $c->spawn(static function () use ($write, $frame): void {
            Time::sleep(0.05);
            Scheduler::current()->fdWrite($write, $frame('terminate'));
        });
        Time::sleep(10.0);
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($cause === CancelCause::Terminate, "{$case}: the root cancelled with Terminate");
    $assert($elapsedMs < 1_000.0, "{$case}: the 10 s timer wait woke on the frame (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'blocked_only_wait_wakes_on_a_signal_frame';
try {
    $cause = $causeOf(static function (ContextContract $c) use ($watch, $frame): void {
        assert($c instanceof Context);
        $write = $watch($c);
        Scheduler::current()->fdWrite($write, $frame('interrupt'));
        $c->channel(0)->receive();
    });
    $assert($cause === CancelCause::Interrupt, "{$case}: the channel receive released with Interrupt, not a deadlock (got " . ($cause?->name ?? 'none') . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'quiet_watch_leaves_a_deadlock_a_deadlock';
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
        "{$case}: the unwakeable receive settles HostFault(deadlock)",
    );
    $assert($elapsedMs < 1_000.0, "{$case}: the deadlock is detected at once (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'signal_watch_does_not_keep_the_loop_alive';
try {
    $scheduler = new Scheduler();
    $pair = $scheduler->pipe();
    $scheduler->watchSignals($pair['read'], static function (CancelCause $cause): void {});
    $ran = false;
    $scheduler->enqueue(new \Fiber(static function () use (&$ran): void {
        Time::sleep(0.01);
        $ran = true;
    }));
    $t0 = hrtime(true);
    $scheduler->run();
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($ran, "{$case}: the loop ran its fiber");
    $assert($elapsedMs < 1_000.0, "{$case}: run() returned once the fiber finished (elapsed {$elapsedMs} ms)");
    $assert($scheduler->isWatchingSignals(), "{$case}: the watch was still live when run() returned");
    $scheduler->unwatchSignals();
    $scheduler->closeHandle($pair['write']);
    $assert(!$scheduler->isWatchingSignals(), "{$case}: unwatchSignals ends the watch");

    $inside = null;
    $result = new Runtime()->run(static function (ContextContract $c) use ($watch, &$inside): string {
        assert($c instanceof Context);
        $watch($c);
        $inside = Scheduler::current();

        return 'done';
    });
    $assert($result === 'done', "{$case}: Runtime::run returns the main value with a live watch");
    $assert($inside instanceof Scheduler && !$inside->isWatchingSignals(), "{$case}: Runtime::run ends the watch on its way out");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'eof_on_the_signal_handle_unwatches';
try {
    $watching = null;
    $cause = $causeOf(static function (ContextContract $c) use ($watch, &$watching): void {
        assert($c instanceof Context);
        $scheduler = Scheduler::current();
        $write = $watch($c);
        $scheduler->closeHandle($write);
        Time::sleep(0.05);
        $watching = $scheduler->isWatchingSignals();
    });
    $assert($cause === null, "{$case}: EOF is not a signal (got " . ($cause?->name ?? 'none') . ')');
    $assert($watching === false, "{$case}: the watch ended on EOF");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'no_endpoint_runs_without_signals';
try {
    $assert(new NativeDuplex()->tryOpen('signals') === null, "{$case}: tryOpen('signals') is null on a host without the endpoint");
    $watching = null;
    $result = new Runtime()->run(static function () use (&$watching): string {
        Time::sleep(0.01);
        $watching = Scheduler::current()->isWatchingSignals();

        return 'ran';
    });
    $assert($result === 'ran', "{$case}: run() works without the endpoint");
    $assert($watching === false, "{$case}: the Runtime watched nothing");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'interrupt_and_terminate_cross_the_fork_codec';
try {
    foreach ([CancelCause::Interrupt, CancelCause::Terminate] as $cause) {
        $back = ProcessCodec::decodeReply(ProcessCodec::encodeCompletion(new Cancelled($cause)), 'id-s', 1, 2);
        $assert(
            $back instanceof Cancelled && $back->cause === $cause,
            "{$case}: Cancelled({$cause->name}) crosses the codec intact",
        );
    }
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$subscribed = Frame::encode(json_encode(['kind' => 'subscribed'], JSON_THROW_ON_ERROR));

/**
 * A scheduler watching a fresh socket pair, with `$frames` already written to it (and the
 * write end closed when `$close`). Returns the scheduler, the write end, and the list the
 * watch callback appends each cause to.
 *
 * @param list<string> $frames
 * @return array{0: Scheduler, 1: int, 2: \ArrayObject<int, CancelCause>}
 */
$watched = static function (array $frames, bool $close = false): array {
    $scheduler = new Scheduler();
    $pair = $scheduler->pipe();
    foreach ($frames as $bytes) {
        $scheduler->fdWrite($pair['write'], $bytes);
    }
    if ($close) {
        $scheduler->closeHandle($pair['write']);
    }
    /** @var \ArrayObject<int, CancelCause> $causes */
    $causes = new \ArrayObject();
    $scheduler->watchSignals($pair['read'], static function (CancelCause $cause) use ($causes): void {
        $causes[] = $cause;
    });

    return [$scheduler, $pair['write'], $causes];
};

/** Milliseconds `awaitSignalSubscription` took on `$scheduler`. */
$timedWait = static function (Scheduler $scheduler): float {
    $t0 = hrtime(true);
    $scheduler->awaitSignalSubscription();

    return (hrtime(true) - $t0) / 1_000_000;
};

$case = 'subscribed_frame_ends_the_subscription_wait_at_once';
try {
    [$scheduler, $write, $causes] = $watched([$subscribed]);
    $elapsedMs = $timedWait($scheduler);
    $assert($elapsedMs < 50.0, "{$case}: the wait returned on the ack (elapsed {$elapsedMs} ms)");
    $assert($scheduler->isWatchingSignals(), "{$case}: the watch stays live after the ack");
    $assert(count($causes) === 0, "{$case}: the ack is not a signal");
    $scheduler->fdWrite($write, $frame('interrupt'));
    $scheduler->enqueue(new \Fiber(static function (): void {
        Time::sleep(0.05);
    }));
    $scheduler->run();
    $assert(
        count($causes) === 1 && $causes[0] === CancelCause::Interrupt,
        "{$case}: a signal after the ack reaches the callback (got " . count($causes) . ' causes)',
    );
    $scheduler->unwatchSignals();
    $scheduler->closeHandle($write);
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'signal_before_the_ack_still_cancels';
try {
    [$scheduler, $write, $causes] = $watched([$frame('terminate'), $subscribed]);
    $elapsedMs = $timedWait($scheduler);
    $assert(
        count($causes) === 1 && $causes[0] === CancelCause::Terminate,
        "{$case}: the signal frame's cause reached the callback (got " . count($causes) . ' causes)',
    );
    $assert($elapsedMs < 50.0, "{$case}: the ack after it ended the wait (elapsed {$elapsedMs} ms)");
    $assert($scheduler->isWatchingSignals(), "{$case}: the watch stays live");
    $scheduler->unwatchSignals();
    $scheduler->closeHandle($write);

    $cause = $causeOf(static function (ContextContract $c) use ($frame, $subscribed): void {
        assert($c instanceof Context);
        $scheduler = Scheduler::current();
        $pair = $scheduler->pipe();
        $scheduler->fdWrite($pair['write'], $frame('interrupt') . $subscribed);
        $scheduler->watchSignals($pair['read'], static function (CancelCause $cause) use ($c): void {
            $c->cancelWith($cause);
        });
        $scheduler->awaitSignalSubscription();
        Time::sleep(10.0);
    });
    $assert($cause === CancelCause::Interrupt, "{$case}: the dispatched cause cancels the run (got " . ($cause?->name ?? 'none') . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'signal_without_an_ack_waits_out_the_bound';
try {
    [$scheduler, $write, $causes] = $watched([$frame('interrupt')]);
    $elapsedMs = $timedWait($scheduler);
    $assert(
        count($causes) === 1 && $causes[0] === CancelCause::Interrupt,
        "{$case}: the signal frame's cause reached the callback (got " . count($causes) . ' causes)',
    );
    $assert($elapsedMs >= 240.0 && $elapsedMs < 500.0, "{$case}: the wait went on for the ack until the bound (elapsed {$elapsedMs} ms)");
    $assert($scheduler->isWatchingSignals(), "{$case}: the watch stays live");
    $scheduler->unwatchSignals();
    $scheduler->closeHandle($write);
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'eof_before_the_ack_unwatches';
try {
    [$scheduler, , $causes] = $watched([], true);
    $elapsedMs = $timedWait($scheduler);
    $assert($elapsedMs < 50.0, "{$case}: the wait ended on EOF (elapsed {$elapsedMs} ms)");
    $assert(!$scheduler->isWatchingSignals(), "{$case}: the watch ended");
    $assert(count($causes) === 0, "{$case}: EOF is not a signal");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'no_frame_gives_up_at_the_bound';
try {
    [$scheduler, $write, $causes] = $watched([]);
    $elapsedMs = $timedWait($scheduler);
    $assert($elapsedMs >= 240.0 && $elapsedMs < 500.0, "{$case}: the wait gave up at the bound (elapsed {$elapsedMs} ms)");
    $assert($scheduler->isWatchingSignals(), "{$case}: the watch stays live");
    $scheduler->fdWrite($write, $frame('terminate'));
    $scheduler->enqueue(new \Fiber(static function (): void {
        Time::sleep(0.05);
    }));
    $scheduler->run();
    $assert(
        count($causes) === 1 && $causes[0] === CancelCause::Terminate,
        "{$case}: a later signal frame still reaches the callback (got " . count($causes) . ' causes)',
    );
    $scheduler->unwatchSignals();
    $scheduler->closeHandle($write);
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'no_endpoint_pays_no_subscription_wait';
try {
    $t0 = hrtime(true);
    $result = new Runtime()->run(static fn (): string => 'ran');
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($result === 'ran', "{$case}: run() returned the main value");
    $assert($elapsedMs < 50.0, "{$case}: run() without the endpoint returned at once (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
