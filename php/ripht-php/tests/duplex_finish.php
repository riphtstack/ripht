<?php

declare(strict_types=1);

/**
 * Graceful half-close on the duplex channel: `Duplex::finish()` writes every accepted
 * outbound frame, shuts the write side, keeps reading until the endpoint's EOF, and parks
 * the caller for the whole exchange. Driven against the test host's `echo` endpoint
 * (`tests/bin/test-host`); its `hold_on_eof=1` knob keeps the endpoint's end open after it
 * reads EOF, so the finish bound and the drain bound are the only ways out; its `marker=`
 * knob writes a file when the endpoint reads EOF, before it closes its own end.
 *
 * Proofs:
 *   - the last frame emitted before finish is acked before the endpoint's EOF;
 *   - finish returns once the endpoint closes, and the close hook fires exactly once;
 *   - the bound expires into `ReactorFault('duplex_finish_timeout')`, close hook once;
 *   - a cancel during finish half-closes and awaits the endpoint's EOF before it propagates;
 *   - cancelling the scope that owns the channel drains it before the cancel reaches the caller;
 *   - against an endpoint that never closes, the cancel propagates at the drain bound, close hook once;
 *   - a cancelled loop with no finish drains before the close hook fires;
 *   - `Runtime::run` returns only after a cancelled channel's drain;
 *   - two channels on one cancelled scope drain concurrently, within one drain bound;
 *   - close on a live channel tears it down without waiting on the endpoint;
 *   - close during a drain ends it at once, close hook once;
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
use Ripht\Duplex\EmitOnClosed;
use Ripht\Duplex\Policy;
use Ripht\Native\ReactorFault;
use Ripht\Outcome\Cancelled;
use Ripht\Runtime\CancelSignal;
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

/** A fresh, not-yet-existing marker path the endpoint writes when it reads EOF. */
$markerPath = static fn (): string => sys_get_temp_dir() . '/' . uniqid('ripht_duplex_finish_', true) . '.marker';

/** @var list<string> $markers every marker path handed out, removed at the end */
$markers = [];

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

/*
 * ---- cancel_during_finish_waits_for_the_far_side ---------------------------------
 * The endpoint reads slowly (0.3 s per cycle), so the cancel lands while finish waits.
 */
$markerWaits = $markerPath();
$markers[] = $markerWaits;
$logWaits = [];
$waitsOutcome = null;
$waitsMarkerAtRethrow = null;
new Runtime()->run(static function (Context $c) use (&$logWaits, &$waitsOutcome, &$waitsMarkerAtRethrow, $markerWaits, $openEcho): void {
    $d = $openEcho($c, Policy::lossless(), "events=0 drain_us=300000 marker={$markerWaits}", $logWaits);
    $scope = $c->child();
    $c->parallel([
        static function (Context $x) use ($scope, $d, $markerWaits, &$waitsOutcome, &$waitsMarkerAtRethrow): void {
            $completions = $scope->parallel([
                static function (Context $y) use ($d, $markerWaits, &$waitsMarkerAtRethrow): string {
                    try {
                        $d->finish(5.0);
                    } catch (CancelSignal $cancel) {
                        $waitsMarkerAtRethrow = file_exists($markerWaits);

                        throw $cancel;
                    }

                    return 'finished';
                },
            ]);
            $waitsOutcome = $completions[0];
        },
        static function (Context $x) use ($scope): void {
            Time::sleep(0.1);
            $scope->cancel();
        },
    ]);
});
$assert($waitsMarkerAtRethrow === true, 'waits: the endpoint had read EOF when finish rethrew the cancel (' . var_export($waitsMarkerAtRethrow, true) . ')');
$assert($waitsOutcome instanceof Cancelled, 'waits: the finishing work settled Cancelled (' . ($waitsOutcome === null ? 'none' : $waitsOutcome::class) . ')');
$assert($closeCount($logWaits) === 1, 'waits: the close hook fired exactly once (' . $closeCount($logWaits) . ')');

/* ---- cancelling_the_scope_that_owns_the_duplex_drains_first ---------------------- */
$markerOwner = $markerPath();
$markers[] = $markerOwner;
$logOwner = [];
$ownerOutcome = null;
$ownerMarkerAtCancel = null;
new Runtime()->run(static function (Context $c) use (&$logOwner, &$ownerOutcome, &$ownerMarkerAtCancel, $markerOwner, $openEcho): void {
    $scope = $c->child();
    $c->parallel([
        static function (Context $x) use ($scope, $markerOwner, $openEcho, &$logOwner, &$ownerOutcome, &$ownerMarkerAtCancel): void {
            $completions = $scope->parallel([
                static function (Context $y) use ($markerOwner, $openEcho, &$logOwner, &$ownerMarkerAtCancel): string {
                    $d = $openEcho($y, Policy::lossless(), "events=0 drain_us=0 marker={$markerOwner}", $logOwner);
                    try {
                        try {
                            Time::sleep(5.0);
                        } finally {
                            $d->finish(5.0);
                        }
                    } catch (CancelSignal $cancel) {
                        $ownerMarkerAtCancel = file_exists($markerOwner);

                        throw $cancel;
                    }

                    return 'slept';
                },
            ]);
            $ownerOutcome = $completions[0];
        },
        static function (Context $x) use ($scope): void {
            Time::sleep(0.1);
            $scope->cancel();
        },
    ]);
});
$assert($ownerMarkerAtCancel === true, 'owner: the endpoint had read EOF when the cancel reached the caller (' . var_export($ownerMarkerAtCancel, true) . ')');
$assert($ownerOutcome instanceof Cancelled, 'owner: the owning work settled Cancelled (' . ($ownerOutcome === null ? 'none' : $ownerOutcome::class) . ')');
$assert($closeCount($logOwner) === 1, 'owner: the close hook fired exactly once (' . $closeCount($logOwner) . ')');

/* ---- cancelling_during_finish_settles_within_the_drain_bound --------------------- */
$logCancel = [];
$cancelOutcome = null;
$cancelAt = null;
$cancelSeconds = null;
new Runtime()->run(static function (Context $c) use (&$logCancel, &$cancelOutcome, &$cancelAt, &$cancelSeconds, $openEcho): void {
    $d = $openEcho($c, Policy::lossless(), 'events=0 drain_us=0 hold_on_eof=1', $logCancel);
    $scope = $c->child();
    $c->parallel([
        static function (Context $x) use ($scope, $d, &$cancelOutcome, &$cancelAt, &$cancelSeconds): void {
            $completions = $scope->parallel([
                static function (Context $y) use ($d): string {
                    $d->finish(5.0);

                    return 'finished';
                },
            ]);
            $cancelOutcome = $completions[0];
            $cancelSeconds = microtime(true) - ($cancelAt ?? 0.0);
        },
        static function (Context $x) use ($scope, &$cancelAt): void {
            Time::sleep(0.1);
            $cancelAt = microtime(true);
            $scope->cancel();
        },
    ]);
});
$assert($cancelOutcome instanceof Cancelled, 'bounded: the finishing work settled Cancelled (' . ($cancelOutcome === null ? 'none' : $cancelOutcome::class) . ')');
$assert($cancelSeconds !== null && $cancelSeconds >= 1.2 && $cancelSeconds <= 1.8, sprintf('bounded: the cancel propagated at the 1.5 s drain bound (%.3f s)', $cancelSeconds ?? -1.0));
$assert($closeCount($logCancel) === 1, 'bounded: the close hook fired exactly once (' . $closeCount($logCancel) . ')');

/* ---- a_cancelled_loop_without_finish_drains -------------------------------------- */
$markerLoop = $markerPath();
$markers[] = $markerLoop;
$loopMarkerAtClose = null;
$loopCloses = 0;
new Runtime()->run(static function (Context $c) use (&$loopMarkerAtClose, &$loopCloses, $markerLoop, $waitUntil): void {
    $scope = $c->child();
    $c->parallel([
        static function (Context $x) use ($scope, $markerLoop, $waitUntil, &$loopMarkerAtClose, &$loopCloses): void {
            $scope->parallel([
                static function (Context $y) use ($markerLoop, $waitUntil, &$loopMarkerAtClose, &$loopCloses): void {
                    $received = [];
                    $d = Duplex::open($y, 'echo', Policy::lossless());
                    $d->onEvent(static function (string $frame) use (&$received): void {
                        $received[] = $frame;
                    });
                    $d->onClose(static function () use ($markerLoop, &$loopMarkerAtClose, &$loopCloses): void {
                        $loopCloses++;
                        $loopMarkerAtClose = file_exists($markerLoop);
                    });
                    $d->emit("events=0 drain_us=0 marker={$markerLoop}");
                    $waitUntil(static function () use (&$received): bool {
                        return in_array('RDY', $received, true);
                    });
                    Time::sleep(5.0);
                },
            ]);
        },
        static function (Context $x) use ($scope): void {
            Time::sleep(0.1);
            $scope->cancel();
        },
    ]);
});
$assert($loopMarkerAtClose === true, 'loop: the endpoint had read EOF before the close hook fired (' . var_export($loopMarkerAtClose, true) . ')');
$assert($loopCloses === 1, "loop: the close hook fired exactly once ({$loopCloses})");

/* ---- run_waits_for_the_drain ----------------------------------------------------- */
$markerRun = $markerPath();
$markers[] = $markerRun;
$logRun = [];
$runRethrew = null;
$runMarkerAtReturn = null;
try {
    new Runtime()->run(static function (Context $c) use (&$logRun, $markerRun, $openEcho): void {
        $openEcho($c, Policy::lossless(), "events=0 drain_us=0 marker={$markerRun}", $logRun);
        $c->cancel();
        Time::sleep(5.0);
    });
} catch (CancelSignal $cancel) {
    $runRethrew = $cancel->cause->name;
    $runMarkerAtReturn = file_exists($markerRun);
}
$assert($runRethrew !== null, 'run: run() rethrew the cancel (' . ($runRethrew ?? 'returned') . ')');
$assert($runMarkerAtReturn === true, 'run: the endpoint had read EOF when run() rethrew (' . var_export($runMarkerAtReturn, true) . ')');
$assert($closeCount($logRun) === 1, 'run: the close hook fired exactly once (' . $closeCount($logRun) . ')');

/* ---- two_duplexes_drain_concurrently --------------------------------------------- */
/** @var list<float> $pairClosedAt */
$pairClosedAt = [];
$pairCancelAt = null;
new Runtime()->run(static function (Context $c) use (&$pairClosedAt, &$pairCancelAt, $waitUntil): void {
    $scope = $c->child();
    $c->parallel([
        static function (Context $x) use ($scope, $waitUntil, &$pairClosedAt): void {
            $scope->parallel([
                static function (Context $y) use ($waitUntil, &$pairClosedAt): void {
                    foreach ([1, 2] as $ignored) {
                        $received = [];
                        $d = Duplex::open($y, 'echo', Policy::lossless());
                        $d->onEvent(static function (string $frame) use (&$received): void {
                            $received[] = $frame;
                        });
                        $d->onClose(static function () use (&$pairClosedAt): void {
                            $pairClosedAt[] = microtime(true);
                        });
                        $d->emit('events=0 drain_us=0 hold_on_eof=1');
                        $waitUntil(static function () use (&$received): bool {
                            return in_array('RDY', $received, true);
                        });
                    }
                    Time::sleep(5.0);
                },
            ]);
        },
        static function (Context $x) use ($scope, &$pairCancelAt): void {
            Time::sleep(0.1);
            $pairCancelAt = microtime(true);
            $scope->cancel();
        },
    ]);
});
$pairSeconds = count($pairClosedAt) === 2 && $pairCancelAt !== null ? max($pairClosedAt) - $pairCancelAt : null;
$assert(count($pairClosedAt) === 2, 'pair: each close hook fired exactly once (' . count($pairClosedAt) . ' of 2)');
$assert($pairSeconds !== null && $pairSeconds >= 1.2 && $pairSeconds <= 2.0, sprintf('pair: both channels drained within one 1.5 s bound (%.3f s)', $pairSeconds ?? -1.0));

/* ---- close_on_a_live_channel_does_not_wait --------------------------------------- */
$logLive = [];
$liveSeconds = null;
new Runtime()->run(static function (Context $c) use (&$logLive, &$liveSeconds, $openEcho, $waitUntil): void {
    $d = $openEcho($c, Policy::lossless(), 'events=0 drain_us=0 hold_on_eof=1', $logLive);
    $started = microtime(true);
    $d->close();
    $waitUntil(static function () use (&$logLive): bool {
        return in_array('CLOSE', $logLive, true);
    }, 1.0);
    $liveSeconds = microtime(true) - $started;
});
$assert($liveSeconds !== null && $liveSeconds < 0.2, sprintf('live close: the channel tore down without waiting on the endpoint (%.3f s)', $liveSeconds ?? -1.0));
$assert($closeCount($logLive) === 1, 'live close: the close hook fired exactly once (' . $closeCount($logLive) . ')');

/* ---- close_during_a_drain_ends_it_at_once ---------------------------------------- */
$logCut = [];
$cutOutcome = null;
$cutSeconds = null;
new Runtime()->run(static function (Context $c) use (&$logCut, &$cutOutcome, &$cutSeconds, $openEcho): void {
    $d = $openEcho($c, Policy::lossless(), 'events=0 drain_us=0 hold_on_eof=1', $logCut);
    $scope = $c->child();
    $cancelAt = null;
    $c->parallel([
        static function (Context $x) use ($scope, $d, &$cutOutcome, &$cutSeconds, &$cancelAt): void {
            $completions = $scope->parallel([
                static function (Context $y) use ($d): string {
                    $d->finish(5.0);

                    return 'finished';
                },
            ]);
            $cutOutcome = $completions[0];
            $cutSeconds = microtime(true) - ($cancelAt ?? 0.0);
        },
        static function (Context $x) use ($scope, $d, &$cancelAt): void {
            Time::sleep(0.1);
            $cancelAt = microtime(true);
            $scope->cancel();
            Time::sleep(0.2);
            $d->close();
        },
    ]);
});
$assert($cutOutcome instanceof Cancelled, 'cut: the finishing work settled Cancelled (' . ($cutOutcome === null ? 'none' : $cutOutcome::class) . ')');
$assert($cutSeconds !== null && $cutSeconds >= 0.15 && $cutSeconds < 0.6, sprintf('cut: close ended the drain before its bound (%.3f s after the cancel)', $cutSeconds ?? -1.0));
$assert($closeCount($logCut) === 1, 'cut: the close hook fired exactly once (' . $closeCount($logCut) . ')');

/*
 * ---- a_scope_cancelled_before_the_loop_runs_still_closes -------------------------
 * The owning scope is cancelled before the scheduler ever runs the loop, so the loop never
 * starts; the owner's reap closes the channel and fires the close hook once.
 */
$unstartedCloses = 0;
$unstartedHandle = null;
new Runtime()->run(static function (Context $c) use (&$unstartedCloses, &$unstartedHandle): void {
    $scope = $c->child();
    $d = Duplex::open($scope, 'echo', Policy::coalesceLatest());
    $d->onClose(static function () use (&$unstartedCloses): void {
        $unstartedCloses++;
    });
    $unstartedHandle = new \ReflectionProperty(Duplex::class, 'handle')->getValue($d);
    $scope->cancel();
});
$unstartedRefusal = is_int($unstartedHandle) ? (ripht_fd_shutdown_write($unstartedHandle)['reason'] ?? 'accepted') : 'no handle';
$assert($unstartedCloses === 1, 'unstarted: the close hook fired exactly once (' . $unstartedCloses . ')');
$assert($unstartedRefusal === 'unknown_handle', 'unstarted: the channel handle was closed (' . $unstartedRefusal . ')');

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
            } catch (EmitOnClosed $refusal) {
                $emitRefusal = [$refusal::class, $refusal->getMessage()];
            }
        },
    ]);
});
$assert(
    $emitRefusal === [EmitOnClosed::class, 'Duplex::emit after finish'],
    'emit: an emit while finishing threw typed EmitOnClosed (' . json_encode($emitRefusal) . ')',
);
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

foreach ($markers as $path) {
    if (file_exists($path)) {
        unlink($path);
    }
}

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
    'skipped' => $skipped,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
