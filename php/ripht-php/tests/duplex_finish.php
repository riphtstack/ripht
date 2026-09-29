<?php

declare(strict_types=1);

/**
 * Graceful half-close on the duplex channel: `Duplex::finish()` writes every accepted
 * outbound frame, shuts the write side, keeps reading until the endpoint's EOF, and parks
 * the caller for the whole exchange. Driven against the test host's `echo` endpoint
 * (`tests/bin/test-host`); its `hold_on_eof=1` knob keeps the endpoint's end open after it
 * reads EOF, so the finish bound and the caller's cancel are the only ways out.
 *
 * Proofs:
 *   - the last frame emitted before finish is acked before the endpoint's EOF;
 *   - finish returns once the endpoint closes, and the close hook fires exactly once;
 *   - the bound expires into `ReactorFault('duplex_finish_timeout')`, close hook once;
 *   - cancelling the caller's scope settles it `Cancelled` at once, close hook once;
 *   - an emit while finishing throws `LogicException`, close hook once;
 *   - finish after close, and a second finish after EOF, return without throwing;
 *   - a refused half-close is rethrown by finish, close hook once;
 *   - the half-close native refuses a std-stream (`not_socket`), unknown, and negative handle.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   tests/bin/test-host tests/duplex_finish.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Native\ReactorFault;
use Ripht\Outcome\Cancelled;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Std;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * Bounded cooperative wait: parks via Time::sleep until `$cond()` holds or the timeout.
 * `$cond` reads live state, so mutable arrays are captured by reference.
 */
$waitUntil = static function (callable $cond, float $timeoutS = 5.0): bool {
    $deadline = microtime(true) + $timeoutS;
    while (microtime(true) < $deadline) {
        if ($cond()) {
            return true;
        }
        Time::sleep(0.002);
    }

    return $cond();
};

/**
 * Open an `echo` duplex, record every inbound frame and every close-hook call into the
 * shared `$log` (close as `CLOSE`), send `$config`, and wait for the endpoint's `RDY`.
 *
 * @param list<string> $log
 */
$openEcho = static function (Context $c, Policy $policy, string $config, array &$log) use ($waitUntil): Duplex {
    $d = Duplex::open($c, 'echo', $policy);
    $d->onEvent(static function (string $frame) use (&$log): void {
        $log[] = $frame;
    });
    $d->onClose(static function () use (&$log): void {
        $log[] = 'CLOSE';
    });
    $d->emit($config);
    $waitUntil(static function () use (&$log): bool {
        return in_array('RDY', $log, true);
    });

    return $d;
};

$closeCount = static fn (array $log): int => count(array_keys($log, 'CLOSE', true));

/* ---- finish_flushes_the_last_frame_before_half_close ----------------------------- */
$logFlush = [];
new Runtime()->run(static function (Context $c) use (&$logFlush, $openEcho): void {
    $d = $openEcho($c, Policy::coalesceLatest(), 'events=0 drain_us=0', $logFlush);
    $d->emit('CMD:last');
    $d->finish();
});
$ackAt = array_search('ACK:CMD:last', $logFlush, true);
$closeAt = array_search('CLOSE', $logFlush, true);
$assert($ackAt !== false, 'flush: the frame emitted just before finish was acked by the endpoint');
$assert($ackAt !== false && $closeAt !== false && $ackAt < $closeAt, 'flush: the ack arrived before the channel tore down');

/* ---- finish_returns_after_far_side_eof ------------------------------------------- */
$logEof = [];
$eofThrew = null;
$secondFinishThrew = null;
new Runtime()->run(static function (Context $c) use (&$logEof, &$eofThrew, &$secondFinishThrew, $openEcho): void {
    $d = $openEcho($c, Policy::lossless(), 'events=0 drain_us=0', $logEof);
    $d->emit('CMD:a');
    $d->emit('CMD:b');
    try {
        $d->finish();
    } catch (\Throwable $e) {
        $eofThrew = $e::class . ': ' . $e->getMessage();
    }
    try {
        $d->finish();
    } catch (\Throwable $e) {
        $secondFinishThrew = $e::class . ': ' . $e->getMessage();
    }
});
$assert($eofThrew === null, 'eof: finish returned without throwing (' . ($eofThrew ?? '') . ')');
$assert(in_array('ACK:CMD:a', $logEof, true) && in_array('ACK:CMD:b', $logEof, true), 'eof: both lossless frames were acked');
$assert($closeCount($logEof) === 1, 'eof: the close hook fired exactly once (' . $closeCount($logEof) . ')');
$assert(end($logEof) === 'CLOSE', 'eof: the close hook fired after every inbound frame');
$assert($secondFinishThrew === null, 'eof: a second finish after EOF returned without throwing (' . ($secondFinishThrew ?? '') . ')');

/* ---- finish_bound_expires_and_tears_down ----------------------------------------- */
$logBound = [];
$boundFault = null;
$boundSeconds = null;
new Runtime()->run(static function (Context $c) use (&$logBound, &$boundFault, &$boundSeconds, $openEcho): void {
    $d = $openEcho($c, Policy::lossless(), 'events=0 drain_us=0 hold_on_eof=1', $logBound);
    $started = microtime(true);
    try {
        $d->finish(0.3);
    } catch (ReactorFault $fault) {
        $boundFault = $fault->getMessage();
    }
    $boundSeconds = microtime(true) - $started;
});
$assert($boundFault === 'duplex_finish_timeout', 'bound: finish threw ReactorFault(duplex_finish_timeout) (' . ($boundFault ?? 'no throw') . ')');
$assert($boundSeconds !== null && $boundSeconds >= 0.25 && $boundSeconds < 1.0, sprintf('bound: finish ended near its 0.3 s bound (%.3f s)', $boundSeconds ?? -1.0));
$assert($closeCount($logBound) === 1, 'bound: the close hook fired exactly once (' . $closeCount($logBound) . ')');

/* ---- cancelling_the_scope_during_finish_settles_immediately ---------------------- */
$logCancel = [];
$cancelOutcome = null;
$cancelSeconds = null;
$cancelClosedSeconds = null;
new Runtime()->run(static function (Context $c) use (&$logCancel, &$cancelOutcome, &$cancelSeconds, &$cancelClosedSeconds, $openEcho, $waitUntil): void {
    $d = $openEcho($c, Policy::lossless(), 'events=0 drain_us=0 hold_on_eof=1', $logCancel);
    $scope = $c->child();
    $started = microtime(true);
    $c->parallel([
        static function (Context $x) use ($scope, $d, &$cancelOutcome, &$cancelSeconds, $started): void {
            $completions = $scope->parallel([
                static function (Context $y) use ($d): string {
                    $d->finish(5.0);

                    return 'finished';
                },
            ]);
            $cancelOutcome = $completions[0];
            $cancelSeconds = microtime(true) - $started;
        },
        static function (Context $x) use ($scope): void {
            Time::sleep(0.1);
            $scope->cancel();
        },
    ]);
    $waitUntil(static function () use (&$logCancel): bool {
        return in_array('CLOSE', $logCancel, true);
    }, 1.0);
    if (in_array('CLOSE', $logCancel, true)) {
        $cancelClosedSeconds = microtime(true) - $started;
    }
});
$assert($cancelOutcome instanceof Cancelled, 'cancel: the finishing work settled Cancelled (' . ($cancelOutcome === null ? 'none' : $cancelOutcome::class) . ')');
$assert($cancelSeconds !== null && $cancelSeconds < 1.0, sprintf('cancel: it settled well under the 5 s bound (%.3f s)', $cancelSeconds ?? -1.0));
$assert($cancelClosedSeconds !== null && $cancelClosedSeconds < 1.0, sprintf('cancel: the channel closed right after the cancel (%.3f s)', $cancelClosedSeconds ?? -1.0));
$assert($closeCount($logCancel) === 1, 'cancel: the close hook fired exactly once (' . $closeCount($logCancel) . ')');

/* ---- emit_after_finish_throws ---------------------------------------------------- */
$logEmit = [];
$emitRefusal = null;
new Runtime()->run(static function (Context $c) use (&$logEmit, &$emitRefusal, $openEcho): void {
    $d = $openEcho($c, Policy::lossless(), 'events=0 drain_us=0', $logEmit);
    $c->parallel([
        static function (Context $x) use ($d): void {
            $d->finish();
        },
        static function (Context $x) use ($d, &$emitRefusal): void {
            try {
                $d->emit('CMD:late');
            } catch (\LogicException $refusal) {
                $emitRefusal = $refusal->getMessage();
            }
        },
    ]);
});
$assert($emitRefusal === 'Duplex::emit after finish', 'emit: an emit while finishing threw LogicException (' . ($emitRefusal ?? 'no throw') . ')');
$assert(!in_array('ACK:CMD:late', $logEmit, true), 'emit: the refused frame never reached the endpoint');
$assert($closeCount($logEmit) === 1, 'emit: the close hook fired exactly once (' . $closeCount($logEmit) . ')');

/* ---- finish_after_close_is_a_no_op ----------------------------------------------- */
$logNoOp = [];
$noOpThrew = null;
new Runtime()->run(static function (Context $c) use (&$logNoOp, &$noOpThrew, $openEcho): void {
    $d = $openEcho($c, Policy::lossless(), 'events=0 drain_us=0', $logNoOp);
    $d->close();
    try {
        $d->finish();
    } catch (\Throwable $e) {
        $noOpThrew = $e::class . ': ' . $e->getMessage();
    }
});
$assert($noOpThrew === null, 'no-op: finish after close returned without throwing (' . ($noOpThrew ?? '') . ')');
$assert($closeCount($logNoOp) === 1, 'no-op: the close hook fired exactly once (' . $closeCount($logNoOp) . ')');

/*
 * ---- a refused half-close reaches the finish caller ------------------------------
 * The write side is shut directly first; the endpoint holds its end open, so the channel
 * stays up. A host that refuses a repeated shutdown (macOS: ENOTCONN) makes finish's own
 * half-close refuse; a host that accepts it cannot exercise the case, which is reported
 * as skipped.
 */
$logRefused = [];
$probe = null;
$refusedFinish = null;
new Runtime()->run(static function (Context $c) use (&$logRefused, &$probe, &$refusedFinish, $openEcho): void {
    $d = $openEcho($c, Policy::coalesceLatest(), 'events=0 drain_us=0 hold_on_eof=1', $logRefused);
    $handle = new \ReflectionProperty(Duplex::class, 'handle')->getValue($d);
    ripht_fd_shutdown_write($handle);
    Time::sleep(0.05);
    $probe = ripht_fd_shutdown_write($handle);
    try {
        $d->finish(0.5);
    } catch (\Throwable $e) {
        $refusedFinish = $e::class . ': ' . $e->getMessage();
    }
});
$skipped = [];
if (($probe['ok'] ?? false) !== true) {
    $expected = ReactorFault::class . ': fd_shutdown_write: ' . ($probe['reason'] ?? '');
    $assert($refusedFinish === $expected, 'refused: finish rethrew the half-close refusal (' . ($refusedFinish ?? 'returned') . ')');
} else {
    $skipped[] = 'refused: this host accepts a repeated SHUT_WR, so a refused half-close cannot be induced';
}
$assert($closeCount($logRefused) === 1, 'refused: the close hook fired exactly once (' . $closeCount($logRefused) . ')');

/* ---- the half-close native refuses non-socket and unknown handles ---------------- */
$refusals = [];
new Runtime()->run(static function (Context $c) use (&$refusals): void {
    foreach (['std' => Std::out(), 'unknown' => PHP_INT_MAX, 'negative' => -1] as $label => $handle) {
        try {
            Scheduler::current()->fdShutdownWrite($handle);
            $refusals[$label] = 'accepted';
        } catch (ReactorFault $fault) {
            $refusals[$label] = $fault->getMessage();
        }
    }
});
$assert(($refusals['std'] ?? null) === 'fd_shutdown_write: not_socket', 'native: a std-stream handle refuses not_socket (' . ($refusals['std'] ?? 'none') . ')');
$assert(($refusals['unknown'] ?? null) === 'fd_shutdown_write: unknown_handle', 'native: an unknown handle refuses unknown_handle (' . ($refusals['unknown'] ?? 'none') . ')');
$assert(($refusals['negative'] ?? null) === 'fd_shutdown_write: bad_handle', 'native: a negative handle refuses bad_handle (' . ($refusals['negative'] ?? 'none') . ')');

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
    'skipped' => $skipped,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
