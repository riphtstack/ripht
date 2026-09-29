<?php

declare(strict_types=1);

/**
 * Waiting for outbound to reach the socket: `Duplex::flush()` parks the caller until every
 * accepted outbound byte is written, then returns with the channel still open. Driven
 * against the test host's `echo` endpoint (`tests/bin/test-host`); its `drain_us=` knob
 * makes the endpoint read one 4 KiB chunk per interval, so a large lossless backlog stays
 * pending past any bound these cases set.
 *
 * Proofs:
 *   - a coalesced frame is on the socket when flush returns: a later emit cannot replace it,
 *     and it is acked even though the caller then runs synchronous work without parking;
 *   - a lossless queue is fully written when flush returns;
 *   - with nothing pending flush returns at once, on an open and on a closed channel;
 *   - the bound expires into `ReactorFault('duplex_flush_timeout')` and the channel stays open;
 *   - a cancel of the flushing scope settles `Cancelled` well before the bound;
 *   - a close while a flush waits on unwritten output throws `ReactorFault('duplex_closed')`,
 *     and so does a flush on a closed channel that still holds unwritten output;
 *   - a flush after a cancellation's drain dropped accepted output throws
 *     `ReactorFault('duplex_closed')`, though nothing is pending any more;
 *   - a flush after a close with every accepted byte written returns at once.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   tests/bin/test-host tests/duplex_flush.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Native\ReactorFault;
use Ripht\Outcome\Cancelled;
use Ripht\Runtime\Runtime;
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

/** Busy work that never parks: the loop fiber cannot run while it does. */
$spin = static function (float $seconds): void {
    $until = hrtime(true) + (int) ($seconds * 1_000_000_000);
    while (hrtime(true) < $until) {
    }
};

/**
 * The stalled far side: the endpoint reads 4 KiB every 2 s, and 4 MiB of lossless output is
 * queued behind it — past any socket buffer — so flush cannot finish inside these bounds.
 */
$stalledConfig = 'events=0 drain_us=2000000';
$stall = static function (Duplex $d): void {
    $body = str_repeat('x', 65536);
    for ($i = 0; $i < 64; $i++) {
        $d->emit($body);
    }
};

/** Whether the channel still holds unwritten outbound, read without changing it. */
$pending = static fn (Duplex $d): bool => (bool) new \ReflectionMethod(Duplex::class, 'hasPendingOut')->invoke($d);

/* ---- flush_writes_the_slot_before_returning -------------------------------------- */
$logSlot = [];
$slotSeconds = null;
$slotThrew = null;
$slotAcksAfterSpin = null;
new Runtime()->run(static function (Context $c) use (&$logSlot, &$slotSeconds, &$slotThrew, &$slotAcksAfterSpin, $openEcho, $spin, $waitUntil): void {
    $d = $openEcho($c, Policy::coalesceLatest(), 'events=0 drain_us=0', $logSlot);
    $d->emit('CMD:a');
    $started = microtime(true);
    try {
        $d->flush();
    } catch (\Throwable $e) {
        $slotThrew = $e::class . ': ' . $e->getMessage();
    }
    $slotSeconds = microtime(true) - $started;
    $d->emit('CMD:b');
    $spin(0.2);
    $waitUntil(static function () use (&$logSlot): bool {
        return in_array('ACK:CMD:b', $logSlot, true);
    });
    $slotAcksAfterSpin = array_values(array_filter($logSlot, static fn (string $frame): bool => str_starts_with($frame, 'ACK:')));
    $d->close();
});
$assert($slotAcksAfterSpin !== null && in_array('ACK:CMD:a', $slotAcksAfterSpin, true), 'slot: the frame emitted before flush was written, not replaced by the next emit (' . json_encode($slotAcksAfterSpin) . ')');
$assert($slotAcksAfterSpin === ['ACK:CMD:a', 'ACK:CMD:b'], 'slot: both frames were acked, in emit order (' . json_encode($slotAcksAfterSpin) . ')');
$assert($slotThrew === null, 'slot: flush returned without throwing (' . ($slotThrew ?? '') . ')');
$assert($slotSeconds !== null && $slotSeconds < 0.1, sprintf('slot: flush returned promptly (%.3f s)', $slotSeconds ?? -1.0));
$assert($closeCount($logSlot) === 1, 'slot: the close hook fired exactly once (' . $closeCount($logSlot) . ')');

$logQueue = [];
$queuePendingAfterFlush = null;
$queueThrew = null;
new Runtime()->run(static function (Context $c) use (&$logQueue, &$queuePendingAfterFlush, &$queueThrew, $openEcho, $pending): void {
    $d = $openEcho($c, Policy::lossless(), 'events=0 drain_us=0', $logQueue);
    $body = str_repeat('q', 65536);
    for ($i = 0; $i < 8; $i++) {
        $d->emit($body);
    }
    try {
        $d->flush();
    } catch (\Throwable $e) {
        $queueThrew = $e::class . ': ' . $e->getMessage();
    }
    $queuePendingAfterFlush = $pending($d);
    $d->close();
});
$assert($queueThrew === null, 'queue: flush returned without throwing (' . ($queueThrew ?? '') . ')');
$assert($queuePendingAfterFlush === false, 'queue: a lossless queue was fully written when flush returned (' . var_export($queuePendingAfterFlush, true) . ')');

/* ---- flush_with_nothing_pending_returns_at_once ---------------------------------- */
$logIdle = [];
$idleOpenSeconds = null;
$idleWakes = null;
$idleClosedSeconds = null;
$idleThrew = null;
new Runtime()->run(static function (Context $c) use (&$logIdle, &$idleOpenSeconds, &$idleWakes, &$idleClosedSeconds, &$idleThrew, $openEcho, $waitUntil): void {
    $d = $openEcho($c, Policy::coalesceLatest(), 'events=0 drain_us=0', $logIdle);
    $wakesBefore = $d->wakeCount();
    $started = hrtime(true);
    $d->flush();
    $idleOpenSeconds = (hrtime(true) - $started) / 1e9;
    $idleWakes = $d->wakeCount() - $wakesBefore;
    $d->close();
    $waitUntil(static function () use (&$logIdle): bool {
        return in_array('CLOSE', $logIdle, true);
    }, 1.0);
    $started = hrtime(true);
    try {
        $d->flush();
    } catch (\Throwable $e) {
        $idleThrew = $e::class . ': ' . $e->getMessage();
    }
    $idleClosedSeconds = (hrtime(true) - $started) / 1e9;
});
$assert($idleOpenSeconds !== null && $idleOpenSeconds < 0.005, sprintf('idle: flush with nothing pending returned at once (%.4f s)', $idleOpenSeconds ?? -1.0));
$assert($idleWakes === 0, 'idle: flush with nothing pending never woke the loop (' . var_export($idleWakes, true) . ' wakes)');
$assert($idleThrew === null, 'idle: flush on a closed channel with nothing pending did not throw (' . ($idleThrew ?? '') . ')');
$assert($idleClosedSeconds !== null && $idleClosedSeconds < 0.005, sprintf('idle: flush on a closed channel returned at once (%.4f s)', $idleClosedSeconds ?? -1.0));

/* ---- flush_bound_expires_without_closing ----------------------------------------- */
$logBound = [];
$boundFault = null;
$boundSeconds = null;
$boundEmitAfter = null;
$boundClosesBeforeClose = null;
new Runtime()->run(static function (Context $c) use (&$logBound, &$boundFault, &$boundSeconds, &$boundEmitAfter, &$boundClosesBeforeClose, $openEcho, $stall, $stalledConfig, $closeCount): void {
    $d = $openEcho($c, Policy::lossless(128), $stalledConfig, $logBound);
    $stall($d);
    $started = microtime(true);
    try {
        $d->flush(0.3);
    } catch (ReactorFault $fault) {
        $boundFault = $fault->getMessage();
    }
    $boundSeconds = microtime(true) - $started;
    try {
        $d->emit('CMD:after');
        $boundEmitAfter = 'accepted';
    } catch (\Throwable $e) {
        $boundEmitAfter = $e::class . ': ' . $e->getMessage();
    }
    Time::sleep(0.05);
    $boundClosesBeforeClose = $closeCount($logBound);
    $d->close();
});
$assert($boundFault === 'duplex_flush_timeout', 'bound: flush threw ReactorFault(duplex_flush_timeout) (' . ($boundFault ?? 'no throw') . ')');
$assert($boundSeconds !== null && $boundSeconds >= 0.25 && $boundSeconds < 1.0, sprintf('bound: flush ended near its 0.3 s bound (%.3f s)', $boundSeconds ?? -1.0));
$assert($boundEmitAfter === 'accepted', 'bound: the channel accepted an emit after the bound expired (' . ($boundEmitAfter ?? 'none') . ')');
$assert($boundClosesBeforeClose === 0, 'bound: the channel stayed open after the bound expired (' . var_export($boundClosesBeforeClose, true) . ' close hooks)');
$assert($closeCount($logBound) === 1, 'bound: the close hook fired exactly once (' . $closeCount($logBound) . ')');

/* ---- flush_is_cancellable -------------------------------------------------------- */
$logCancel = [];
$cancelOutcome = null;
$cancelSeconds = null;
new Runtime()->run(static function (Context $c) use (&$logCancel, &$cancelOutcome, &$cancelSeconds, $openEcho, $stall, $stalledConfig): void {
    $d = $openEcho($c, Policy::lossless(128), $stalledConfig, $logCancel);
    $stall($d);
    $scope = $c->child();
    $cancelAt = null;
    $c->parallel([
        static function (Context $x) use ($scope, $d, &$cancelOutcome, &$cancelSeconds, &$cancelAt): void {
            $completions = $scope->parallel([
                static function (Context $y) use ($d): string {
                    $d->flush(5.0);

                    return 'flushed';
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
    $d->close();
});
$assert($cancelOutcome instanceof Cancelled, 'cancel: the flushing work settled Cancelled (' . ($cancelOutcome === null ? 'none' : $cancelOutcome::class) . ')');
$assert($cancelSeconds !== null && $cancelSeconds < 0.5, sprintf('cancel: the cancel reached the flush well before its 5 s bound (%.3f s)', $cancelSeconds ?? -1.0));
$assert($closeCount($logCancel) === 1, 'cancel: the close hook fired exactly once (' . $closeCount($logCancel) . ')');

/* ---- flush_on_teardown_with_pending_throws_closed -------------------------------- */
$logTorn = [];
$tornFault = null;
$tornSeconds = null;
$tornLateFault = null;
new Runtime()->run(static function (Context $c) use (&$logTorn, &$tornFault, &$tornSeconds, &$tornLateFault, $openEcho, $stall, $stalledConfig): void {
    $d = $openEcho($c, Policy::lossless(128), $stalledConfig, $logTorn);
    $stall($d);
    $closeAt = null;
    $c->parallel([
        static function (Context $x) use ($d, &$tornFault, &$tornSeconds, &$closeAt): void {
            try {
                $d->flush(5.0);
                $tornFault = 'returned';
            } catch (ReactorFault $fault) {
                $tornFault = $fault->getMessage();
            }
            $tornSeconds = microtime(true) - ($closeAt ?? 0.0);
        },
        static function (Context $x) use ($d, &$closeAt): void {
            Time::sleep(0.1);
            $closeAt = microtime(true);
            $d->close();
        },
    ]);
    try {
        $d->flush(5.0);
        $tornLateFault = 'returned';
    } catch (ReactorFault $fault) {
        $tornLateFault = $fault->getMessage();
    }
});
$assert($tornFault === 'duplex_closed', 'torn: a close while flush waited threw ReactorFault(duplex_closed) (' . ($tornFault ?? 'none') . ')');
$assert($tornSeconds !== null && $tornSeconds < 0.5, sprintf('torn: the waiting flush resumed at the teardown, not its bound (%.3f s)', $tornSeconds ?? -1.0));
$assert($tornLateFault === 'duplex_closed', 'torn: flush on a closed channel with unwritten output threw ReactorFault(duplex_closed) (' . ($tornLateFault ?? 'none') . ')');
$assert($closeCount($logTorn) === 1, 'torn: the close hook fired exactly once (' . $closeCount($logTorn) . ')');

/* ---- flush_after_a_dropping_drain_throws_closed ---------------------------------- */
$logDropped = [];
$droppedDuplex = null;
$droppedPendingAtCancel = null;
$droppedFault = null;
new Runtime()->run(static function (Context $c) use (&$logDropped, &$droppedDuplex, &$droppedPendingAtCancel, &$droppedFault, $openEcho, $stall, $stalledConfig, $pending, $waitUntil): void {
    $scope = $c->child();
    $c->parallel([
        static function (Context $x) use ($scope, $openEcho, $stall, $stalledConfig, &$logDropped, &$droppedDuplex): void {
            $scope->parallel([
                static function (Context $y) use ($openEcho, $stall, $stalledConfig, &$logDropped, &$droppedDuplex): void {
                    $d = $openEcho($y, Policy::lossless(128), $stalledConfig, $logDropped);
                    $droppedDuplex = $d;
                    $stall($d);
                    Time::sleep(5.0);
                },
            ]);
        },
        static function (Context $x) use ($scope, $pending, &$droppedDuplex, &$droppedPendingAtCancel): void {
            Time::sleep(0.3);
            $droppedPendingAtCancel = $droppedDuplex instanceof Duplex && $pending($droppedDuplex);
            $scope->cancel();
        },
    ]);
    $waitUntil(static function () use (&$logDropped): bool {
        return in_array('CLOSE', $logDropped, true);
    });
    if (!$droppedDuplex instanceof Duplex) {
        return;
    }
    try {
        $droppedDuplex->flush(1.0);
        $droppedFault = 'returned';
    } catch (ReactorFault $fault) {
        $droppedFault = $fault->getMessage();
    }
});
$assert($droppedPendingAtCancel === true, 'dropped: the channel held unwritten output when its owning scope was cancelled (' . var_export($droppedPendingAtCancel, true) . ')');
$assert($droppedFault === 'duplex_closed', 'dropped: flush after the drain dropped accepted output threw ReactorFault(duplex_closed) (' . ($droppedFault ?? 'none') . ')');
$assert($closeCount($logDropped) === 1, 'dropped: the close hook fired exactly once (' . $closeCount($logDropped) . ')');

/* ---- flush_after_a_clean_close_returns ------------------------------------------- */
$logClean = [];
$cleanThrew = null;
$cleanSeconds = null;
new Runtime()->run(static function (Context $c) use (&$logClean, &$cleanThrew, &$cleanSeconds, $openEcho, $waitUntil): void {
    $d = $openEcho($c, Policy::lossless(), 'events=0 drain_us=0', $logClean);
    $d->emit('CMD:a');
    $d->emit('CMD:b');
    $d->flush();
    $d->close();
    $waitUntil(static function () use (&$logClean): bool {
        return in_array('CLOSE', $logClean, true);
    }, 1.0);
    $started = hrtime(true);
    try {
        $d->flush();
    } catch (\Throwable $e) {
        $cleanThrew = $e::class . ': ' . $e->getMessage();
    }
    $cleanSeconds = (hrtime(true) - $started) / 1e9;
});
$assert($cleanThrew === null, 'clean: flush after a close with everything written did not throw (' . ($cleanThrew ?? '') . ')');
$assert($cleanSeconds !== null && $cleanSeconds < 0.005, sprintf('clean: flush after a clean close returned at once (%.4f s)', $cleanSeconds ?? -1.0));
$assert($closeCount($logClean) === 1, 'clean: the close hook fired exactly once (' . $closeCount($logClean) . ')');

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
