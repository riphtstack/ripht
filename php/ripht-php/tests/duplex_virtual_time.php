<?php

declare(strict_types=1);

/**
 * The deterministic clock with a duplex parked, driven against the test host's `echo`
 * endpoint (`tests/bin/test-host`). A parked duplex holds the virtual clock unless its
 * owner releases it with `Duplex::holdTime(false)`; an explicit `holdTime(true)` that
 * waits past the Runtime's held-clock limit without input resumes the parked loop with a
 * `ReactorFault`.
 *
 *   A) Release: with the channel released, `Time::sleep(1.0)` advances virtual time by
 *      1 s without waiting that second in real time.
 *   B) Untracked: a channel that never called `holdTime` waits for its input before a
 *      pending timer fires, and a held-clock limit never reaches it.
 *   C) Ready first: input already readable, and the fiber it makes runnable, run before
 *      virtual time moves to a pending timer.
 *   D) No leaked state: `close()` and `finish()` during a hold drop the channel's clock
 *      state, and virtual time advances afterwards.
 *   E) Stuck hold: an explicit hold with no input past the limit resumes the parked fiber
 *      with `ReactorFault('duplex held the virtual clock for 0.5 s without input')`, at the
 *      scheduler and through a `Duplex`, whose `closedBy()` names that fault inside the
 *      close hook; a clean `finish()` or `close()` leaves `closedBy()` null.
 *   F) Real clock: `holdTime` records nothing and a sleep takes its real time.
 *   G) Waiting on the peer holds the clock: on a released channel, `finish()` waits for the
 *      endpoint's EOF and `flush()` for its drain, rather than timing out on a deadline the
 *      clock jumped to; afterwards the channel is released again.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   tests/bin/test-host tests/duplex_virtual_time.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Channel;
use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Native\Duplex as NativeDuplex;
use Ripht\Native\ReactorFault;
use Ripht\Runtime\ClockRefused;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

const SECOND_NS = 1_000_000_000;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * Open an `echo` duplex whose inbound frames land on a channel, and return once its `RDY`
 * arrived. The channel lets a deterministic test wait for a frame without a timer.
 *
 * @return array{0: Duplex, 1: Channel<string>}
 */
$openEcho = static function (Context $c, string $config = 'events=0 drain_us=0'): array {
    $duplex = Duplex::open($c, 'echo', Policy::lossless());
    /** @var Channel<string> $frames */
    $frames = $c->channel(64);
    $duplex->onEvent(static function (string $frame) use ($frames): void {
        $frames->send($frame);
    });
    $duplex->emit($config);
    $frames->receive();

    return [$duplex, $frames];
};

/** @param Channel<string> $frames */
$receiveUntil = static function (Channel $frames, string $wanted): void {
    while ($frames->receive() !== $wanted) {
    }
};

/* ---- A) a released channel lets virtual time advance ----------------------------- */
$a = Runtime::deterministic()->run(static function (Context $c) use ($openEcho): array {
    [$duplex] = $openEcho($c);
    $duplex->holdTime(false);
    $scheduler = Scheduler::current();
    $virtual = $scheduler->now();
    $real = hrtime(true);
    Time::sleep(1.0);
    $result = ['advancedNs' => $scheduler->now() - $virtual, 'realNs' => hrtime(true) - $real];
    $duplex->close();

    return $result;
});
$assert($a['advancedNs'] === SECOND_NS, "A: virtual time advanced exactly 1 s ({$a['advancedNs']} ns)");
$assert($a['realNs'] < SECOND_NS / 2, "A: the virtual second took little real time ({$a['realNs']} ns < 0.5 s)");

/* ---- B) an untracked channel waits for its input ---------------------------------- */
$orderB = [];
$realB = 0;
Runtime::deterministic(heldClockLimit: 0.2)->run(static function (Context $c) use ($openEcho, $receiveUntil, &$orderB, &$realB): void {
    [$duplex, $frames] = $openEcho($c, 'events=0 drain_us=600000');
    $scheduler = Scheduler::current();
    $start = $scheduler->now();
    $c->spawn(static function () use ($scheduler, $start, &$orderB): void {
        Time::sleep(1.0);
        $orderB[] = 'timer@' . ($scheduler->now() - $start);
    });
    $real = hrtime(true);
    $duplex->emit('CMD:x');
    $receiveUntil($frames, 'ACK:CMD:x');
    $orderB[] = 'ack@' . ($scheduler->now() - $start);
    $realB = hrtime(true) - $real;
    $duplex->close();
});
$assert($orderB === ['ack@0', 'timer@' . SECOND_NS], 'B: the untracked ACK arrived before the pending timer, at the same virtual instant (' . implode(', ', $orderB) . ')');
$assert($realB > 200_000_000, "B: the ACK waited past the 0.2 s held-clock limit ({$realB} ns) without a fault");

/* ---- C) ready input and the fiber it wakes run before the clock moves ------------- */
$orderC = Runtime::deterministic()->run(static function (Context $c) use ($openEcho): array {
    [$duplex, $frames] = $openEcho($c);
    $duplex->holdTime(false);
    $scheduler = Scheduler::current();
    $start = $scheduler->now();
    $order = [];
    $c->spawn(static function () use ($frames, $scheduler, $start, &$order): void {
        while ($frames->receive() !== 'ACK:CMD:x') {
        }
        $order[] = 'consumer@' . ($scheduler->now() - $start);
    });
    $duplex->emit('CMD:x');
    $duplex->flush();
    /** Block the carrier so the ACK is readable before the loop next waits. */
    usleep(50_000);
    Time::sleep(1.0);
    $order[] = 'timer@' . ($scheduler->now() - $start);
    $duplex->close();

    return $order;
});
$assert($orderC === ['consumer@0', 'timer@' . SECOND_NS], 'C: the readable ACK and the fiber it woke ran before virtual time moved (' . implode(', ', $orderC) . ')');

/* ---- D) close and finish during a hold leave no clock state ----------------------- */
foreach (['close', 'finish'] as $end) {
    $d = Runtime::deterministic()->run(static function (Context $c) use ($openEcho, $end): array {
        [$duplex] = $openEcho($c);
        $duplex->holdTime(true);
        $scheduler = Scheduler::current();
        if ($end === 'close') {
            $duplex->close();
        } else {
            $duplex->finish();
        }
        $virtual = $scheduler->now();
        $real = hrtime(true);
        Time::sleep(1.0);

        return [
            'states' => $scheduler->clockStates(),
            'advancedNs' => $scheduler->now() - $virtual,
            'realNs' => hrtime(true) - $real,
        ];
    });
    $assert($d['states'] === 0, "D: {$end}() during a hold dropped the channel's clock state ({$d['states']} left)");
    $assert($d['advancedNs'] === SECOND_NS, "D: after {$end}() virtual time advanced exactly 1 s ({$d['advancedNs']} ns)");
    $assert($d['realNs'] < SECOND_NS / 2, "D: after {$end}() the virtual second took little real time ({$d['realNs']} ns)");
}

/* ---- E) a stuck explicit hold resumes the parked fiber with a fault --------------- */
$scheduler = new Scheduler(true, heldClockLimitNs: 500_000_000);
$handle = new NativeDuplex()->open('echo');
$scheduler->holdClock($handle, true);
$fault = null;
$faultRealNs = null;
$real = hrtime(true);
$scheduler->enqueue($scheduler->fiber(static function () use ($scheduler, $handle, $real, &$fault, &$faultRealNs): void {
    try {
        $scheduler->parkDuplex($handle, false);
    } catch (ReactorFault $caught) {
        $fault = $caught->getMessage();
    }
    $faultRealNs = hrtime(true) - $real;
}, null));
$scheduler->run();
$scheduler->closeHandle($handle);
$assert($fault === 'duplex held the virtual clock for 0.5 s without input', 'E: the parked fiber resumed with the held-clock fault (' . var_export($fault, true) . ')');
$assert($faultRealNs !== null && $faultRealNs >= 450_000_000 && $faultRealNs < 2 * SECOND_NS, 'E: the fault came after the 0.5 s limit and within 2 s (' . var_export($faultRealNs, true) . ' ns)');

$e = Runtime::deterministic(heldClockLimit: 0.5)->run(static function (Context $c) use ($openEcho): array {
    [$duplex] = $openEcho($c);
    $closedRealNs = null;
    $closedBy = null;
    $takeInsideHook = null;
    try {
        $duplex->takeClosedBy();
    } catch (\LogicException $error) {
        $takeBeforeClose = $error;
    }
    $real = hrtime(true);
    $duplex->onClose(static function () use ($duplex, $real, &$closedRealNs, &$closedBy, &$takeInsideHook): void {
        $closedRealNs = hrtime(true) - $real;
        $closedBy = $duplex->closedBy();
        try {
            $duplex->takeClosedBy();
        } catch (\LogicException $error) {
            $takeInsideHook = $error;
        }
    });
    $duplex->holdTime(true);
    $scheduler = Scheduler::current();
    $virtual = $scheduler->now();
    Time::sleep(5.0);

    return [
        'closedRealNs' => $closedRealNs,
        'closedBy' => $closedBy,
        'duplex' => $duplex,
        'takeBeforeClose' => $takeBeforeClose ?? null,
        'takeInsideHook' => $takeInsideHook,
        'advancedNs' => $scheduler->now() - $virtual,
        'realNs' => hrtime(true) - $real,
    ];
});
$assert($e['closedRealNs'] !== null && $e['closedRealNs'] >= 450_000_000 && $e['closedRealNs'] < 2 * SECOND_NS, 'E: the stuck channel tore down after the limit and within 2 s (' . var_export($e['closedRealNs'], true) . ' ns)');
$assert(
    $e['closedBy'] instanceof ReactorFault && $e['closedBy']->getMessage() === 'duplex held the virtual clock for 0.5 s without input',
    'E: inside onClose, closedBy() is the held-clock ReactorFault (' . var_export($e['closedBy']?->getMessage(), true) . ')',
);
$assert($e['takeBeforeClose'] instanceof \LogicException, 'E: takeClosedBy() refuses before teardown');
$assert($e['takeInsideHook'] instanceof \LogicException, 'E: takeClosedBy() refuses until the close hook finishes');
$assert($e['duplex']->closedBy() === $e['closedBy'], 'E: closedBy() keeps the exact throwable until it is taken');
$taken = $e['duplex']->takeClosedBy();
$assert($taken === $e['closedBy'], 'E: takeClosedBy() returns the exact original throwable');
$assert($e['duplex']->closedBy() === null, 'E: takeClosedBy() clears the duplex reference');
$assert($e['advancedNs'] === 5 * SECOND_NS, "E: once the channel was down, virtual time advanced to the timer ({$e['advancedNs']} ns)");
$assert($e['realNs'] < 2 * SECOND_NS, "E: the whole wait stayed within 2 s of real time ({$e['realNs']} ns)");

/* ---- E) a clean finish or close leaves no closing fault ------------------------- */
foreach (['finish', 'close'] as $end) {
    $clean = Runtime::deterministic()->run(static function (Context $c) use ($openEcho, $end): array {
        [$duplex] = $openEcho($c);
        $duplex->holdTime(true);
        $inHook = 'unset';
        $duplex->onClose(static function () use ($duplex, &$inHook): void {
            $inHook = $duplex->closedBy();
        });
        if ($end === 'finish') {
            $duplex->finish();
        } else {
            $duplex->close();
        }
        Time::sleep(0.1);

        return ['inHook' => $inHook, 'after' => $duplex->closedBy()];
    });
    $assert($clean['inHook'] === null && $clean['after'] === null, "E: a clean {$end}() leaves closedBy() null (in hook: " . get_debug_type($clean['inHook']) . ', after: ' . get_debug_type($clean['after']) . ')');
}

/* ---- H) teardown releases callback and scope references -------------------------- */
$handlerToken = new \stdClass();
$closeToken = new \stdClass();
$ownerToken = new \stdClass();
$handlerReference = \WeakReference::create($handlerToken);
$closeReference = \WeakReference::create($closeToken);
$ownerReference = \WeakReference::create($ownerToken);
$released = Runtime::deterministic()->run(static function (Context $c) use ($openEcho, $handlerToken, $closeToken, $ownerToken): Duplex {
    [$duplex] = $openEcho($c);
    $duplex->onEvent(static function () use ($handlerToken): void {
        assert($handlerToken instanceof \stdClass);
    });
    $duplex->onClose(static function () use ($closeToken): void {
        assert($closeToken instanceof \stdClass);
    });
    $c->onReap(static function () use ($ownerToken): void {
        assert($ownerToken instanceof \stdClass);
    });
    $duplex->close();
    Time::sleep(0.1);

    return $duplex;
});
unset($handlerToken, $closeToken, $ownerToken);
gc_collect_cycles();
$assert($handlerReference->get() === null, 'H: a completed duplex releases its event handler');
$assert($closeReference->get() === null, 'H: a completed duplex releases its close hook');
$assert($ownerReference->get() === null, 'H: a completed duplex releases its owner context graph');
$assert($released->takeClosedBy() === null, 'H: a clean completed duplex transfers no throwable');

/* ---- I) invalid and overflowing bounds refuse before channel state changes ------- */
$i = Runtime::deterministic()->run(static function (Context $c) use ($openEcho, $receiveUntil): array {
    [$duplex, $frames] = $openEcho($c);
    $duplex->holdTime(false);
    $refused = [];
    foreach ([['finish', NAN], ['flush', INF]] as [$method, $seconds]) {
        try {
            $duplex->{$method}($seconds);
        } catch (ClockRefused) {
            $refused[] = $method;
        }
    }
    $duplex->emit('CMD:still-open');
    $receiveUntil($frames, 'ACK:CMD:still-open');
    Time::sleepNanoseconds(PHP_INT_MAX - 1);
    try {
        $duplex->finish(0.000_000_002);
    } catch (ClockRefused) {
        $refused[] = 'overflow';
    }
    $duplex->close();

    return $refused;
});
$assert($i === ['finish', 'flush', 'overflow'], 'I: invalid bounds and absolute overflow refuse before the channel changes state');

$noOpRefusals = Runtime::deterministic()->run(static function (Context $c) use ($openEcho): array {
    [$duplex] = $openEcho($c);
    $refused = [];
    try {
        $duplex->flush(INF);
    } catch (ClockRefused) {
        $refused[] = 'empty-flush';
    }
    $duplex->close();
    Time::sleep(0.1);
    try {
        $duplex->finish(NAN);
    } catch (ClockRefused) {
        $refused[] = 'closed-finish';
    }

    return $refused;
});
$assert(
    $noOpRefusals === ['empty-flush', 'closed-finish'],
    'I: invalid bounds are refused before empty or closed no-op state checks',
);

/* ---- G) finish and flush hold the clock while they wait on the peer --------------- */
$g = Runtime::deterministic()->run(static function (Context $c) use ($openEcho): array {
    $finishFaults = 0;
    for ($i = 0; $i < 50; $i++) {
        [$duplex] = $openEcho($c);
        $duplex->holdTime(false);
        try {
            $duplex->finish();
        } catch (ReactorFault) {
            $finishFaults++;
        }
    }

    [$slow] = $openEcho($c, 'events=0 drain_us=2000 hold_on_eof=0');
    $slow->holdTime(false);
    $flushFault = null;
    try {
        for ($i = 0; $i < 64; $i++) {
            $slow->emit(str_repeat('x', 16384));
        }
        $slow->flush();
    } catch (ReactorFault $fault) {
        $flushFault = $fault->getMessage();
    }
    $scheduler = Scheduler::current();
    $virtual = $scheduler->now();
    $real = hrtime(true);
    Time::sleep(1.0);
    $after = ['advancedNs' => $scheduler->now() - $virtual, 'realNs' => hrtime(true) - $real];
    $slow->close();

    return ['finishFaults' => $finishFaults, 'flushFault' => $flushFault] + $after;
});
$assert($g['finishFaults'] === 0, "G: finish() on a released channel waited for the endpoint ({$g['finishFaults']} of 50 timed out)");
$assert($g['flushFault'] === null, 'G: flush() on a released channel waited for the drain (' . var_export($g['flushFault'], true) . ')');
$assert($g['advancedNs'] === SECOND_NS && $g['realNs'] < SECOND_NS / 2, "G: after flush() the channel was released again (advanced {$g['advancedNs']} ns in {$g['realNs']} ns real)");

/* ---- F) the real clock ignores holdTime ------------------------------------------- */
$f = new Runtime()->run(static function (Context $c) use ($openEcho): array {
    [$duplex] = $openEcho($c);
    $duplex->holdTime(false);
    $scheduler = Scheduler::current();
    $real = hrtime(true);
    Time::sleep(0.2);
    $result = ['states' => $scheduler->clockStates(), 'realNs' => hrtime(true) - $real];
    $duplex->close();

    return $result;
});
$assert($f['states'] === 0, "F: the real clock recorded no clock state ({$f['states']})");
$assert($f['realNs'] >= 190_000_000, "F: the real sleep took its real time ({$f['realNs']} ns)");

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
