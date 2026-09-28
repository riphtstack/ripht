<?php

declare(strict_types=1);

/**
 * C18 (#2) — the general bidirectional duplex channel: a PERSISTENT PHP<->Rust channel
 * over ONE reactor handle to a NAMED Rust endpoint, with TWO INDEPENDENT framed streams
 * (outbound commands + inbound events) multiplexed on the single-owner loop. Driven
 * against the sandbox `echo` test endpoint, which acks each command, steadily emits
 * events, can drain slowly, can emit-before-reading, and touches a cleanup marker on EOF.
 *
 * Six proofs:
 *   A) emit->endpoint + endpoint->PHP — commands are acked, all events arrive in order,
 *      plus observable close (the endpoint sees EOF + writes its marker, the PHP hook fires).
 *   B) coalesce-latest drops stale — a fast blast over a slow endpoint collapses to the
 *      LATEST command, never a blocked fiber.
 *   C) lossless delivers ALL N in order — the contrast to (B) under the same pressure.
 *   D) NO-HOL — inbound events keep being delivered WHILE outbound is backed up.
 *   E) no busy-wake — over an idle window the loop PARKS (a ticker makes full progress
 *      and the loop's wake count stays flat).
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c18_duplex -- --test-threads=1
 *   ./target/debug/run_php php/tests/c18_duplex.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** A fresh, not-yet-existing marker path the endpoint will create on EOF. */
$markerPath = static fn (): string => sys_get_temp_dir() . '/' . uniqid('ripht_c18_', true) . '.marker';

/**
 * Bounded cooperative wait: parks via Time::sleep until `$cond()` holds or the timeout.
 * The caller's `$cond` MUST read live state (capture mutable arrays by reference) — a
 * value-captured array snapshots and never observes later appends.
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

$onlyPrefixed = static fn (array $frames, string $prefix): array => array_values(
    array_filter($frames, static fn (string $f): bool => str_starts_with($f, $prefix)),
);

$markers = [];

/* ---- A) basic bidirectional + observable close (fast endpoint) ------------------- */
$markerA = $markerPath();
$markers[] = $markerA;
$receivedA = [];
$closedA = false;
new Runtime()->run(static function (Context $c) use (&$receivedA, &$closedA, $markerA, $assert, $waitUntil, $onlyPrefixed): void {
    $d = Duplex::open($c, 'echo', Policy::lossless());
    $d->onEvent(static function (string $f) use (&$receivedA): void {
        $receivedA[] = $f;
    });
    $d->onClose(static function () use (&$closedA): void {
        $closedA = true;
    });
    $d->emit("events=5 drain_us=0 marker={$markerA}");
    $waitUntil(static function () use (&$receivedA): bool {
        return in_array('RDY', $receivedA, true);
    });

    $d->emit('CMD:a');
    $d->emit('CMD:b');
    $d->emit('CMD:c');
    $waitUntil(static function () use (&$receivedA, $onlyPrefixed): bool {
        return count($onlyPrefixed($receivedA, 'EV:')) >= 5 && count($onlyPrefixed($receivedA, 'ACK:')) >= 3;
    });

    $d->close();
    $waitUntil(static function () use ($markerA): bool {
        return file_exists($markerA);
    });

    $events = $onlyPrefixed($receivedA, 'EV:');
    $acks = $onlyPrefixed($receivedA, 'ACK:');
    $assert($events === ['EV:0', 'EV:1', 'EV:2', 'EV:3', 'EV:4'], 'A: all 5 events received in order (endpoint->PHP, lossless inbound)');
    $assert(
        in_array('ACK:CMD:a', $acks, true) && in_array('ACK:CMD:b', $acks, true) && in_array('ACK:CMD:c', $acks, true),
        'A: the endpoint acked all 3 commands (emit->endpoint)',
    );
    $assert($closedA === true, 'A: the PHP-side close hook fired (observable RAII)');
    $assert(file_exists($markerA), 'A: the endpoint saw EOF and wrote its cleanup marker (observable close, far-side)');
});

/* ---- B) coalesce-latest drops stale (slow endpoint) ------------------------------ */
$markerB = $markerPath();
$markers[] = $markerB;
$receivedB = [];
new Runtime()->run(static function (Context $c) use (&$receivedB, $markerB, $assert, $waitUntil, $onlyPrefixed): void {
    $emitted = 500;
    $d = Duplex::open($c, 'echo', Policy::coalesceLatest());
    $d->onEvent(static function (string $f) use (&$receivedB): void {
        $receivedB[] = $f;
    });
    $d->emit("events=0 drain_us=4000 marker={$markerB}");
    $waitUntil(static function () use (&$receivedB): bool {
        return in_array('RDY', $receivedB, true);
    });

    /** Blast faster than the slow endpoint drains: the single slot keeps only the latest. */
    for ($i = 0; $i < $emitted; $i++) {
        $d->emit("CMD:{$i}");
    }
    $waitUntil(static function () use (&$receivedB, $onlyPrefixed): bool {
        return $onlyPrefixed($receivedB, 'ACK:') !== [];
    });
    Time::sleep(0.03);

    $d->close();
    $waitUntil(static function () use ($markerB): bool {
        return file_exists($markerB);
    });

    $acks = $onlyPrefixed($receivedB, 'ACK:');
    $count = count($acks);
    $assert($count < $emitted, "B: coalesce dropped stale — {$count} acks < {$emitted} emitted");
    $assert($count <= 20, "B: coalesce collapsed the blast massively ({$count} <= 20)");
    $last = $acks === [] ? null : $acks[array_key_last($acks)];
    $assert($last === 'ACK:CMD:' . ($emitted - 1), 'B: the LATEST command survived coalescing (last ack = CMD:' . ($emitted - 1) . ')');
});

/* ---- C) lossless delivers ALL N in order (the contrast to B) --------------------- */
$markerC = $markerPath();
$markers[] = $markerC;
$receivedC = [];
new Runtime()->run(static function (Context $c) use (&$receivedC, $markerC, $assert, $waitUntil, $onlyPrefixed): void {
    $n = 50;
    $d = Duplex::open($c, 'echo', Policy::lossless(outboundCapacity: 4));
    $d->onEvent(static function (string $f) use (&$receivedC): void {
        $receivedC[] = $f;
    });
    $d->emit("events=0 drain_us=0 marker={$markerC}");
    $waitUntil(static function () use (&$receivedC): bool {
        return in_array('RDY', $receivedC, true);
    });

    /** More commands than the FIFO holds: emit backpressures, none are dropped. */
    for ($i = 0; $i < $n; $i++) {
        $d->emit("CMD:{$i}");
    }
    $waitUntil(static function () use (&$receivedC, $n, $onlyPrefixed): bool {
        return count($onlyPrefixed($receivedC, 'ACK:')) >= $n;
    });

    $d->close();
    $waitUntil(static function () use ($markerC): bool {
        return file_exists($markerC);
    });

    $acks = $onlyPrefixed($receivedC, 'ACK:');
    $expected = array_map(static fn (int $i): string => "ACK:CMD:{$i}", range(0, $n - 1));
    $assert($acks === $expected, "C: lossless delivered ALL {$n} commands in order (contrast to coalesce)");
});

/* ---- D) NO-HOL: inbound progresses while outbound is backed up ------------------- */
$markerD = $markerPath();
$markers[] = $markerD;
$receivedD = [];
$noHolSeen = 0;
$evDuringPending = 0;
new Runtime()->run(static function (Context $c) use (&$receivedD, &$noHolSeen, &$evDuringPending, $markerD, $waitUntil, $onlyPrefixed): void {
    /**
     * Large command bodies (16 KiB) so the outbound overflows the OS socket buffer and the
     * loop holds an unsent fragment (pending). The endpoint's `emit_first` phase emits ALL
     * its events BEFORE reading any command, so the socket fills and STAYS full (nothing
     * drains it) while those inbound events keep arriving — outbound provably backed up,
     * inbound provably flowing, no OS-buffer-size luck.
     */
    $filler = str_repeat('x', 16384);
    $d = Duplex::open($c, 'echo', Policy::lossless(outboundCapacity: 2));
    $d->onEvent(static function (string $f) use (&$receivedD): void {
        $receivedD[] = $f;
    });
    $d->emit("events=50 drain_us=1000 emit_first=1 marker={$markerD}");
    $waitUntil(static function () use (&$receivedD): bool {
        return in_array('RDY', $receivedD, true);
    });

    /**
     * The blaster and the observer are SEPARATE fibers: the blaster parks under
     * backpressure (the loop cannot drain while the endpoint withholds reads), so a second
     * fiber must observe the no-HOL counter and close — which releases the parked blaster.
     */
    $c->parallel([
        static function (Context $x) use ($d, $filler): string {
            try {
                for ($i = 0; $i < 10; $i++) {
                    $d->emit("CMD:{$i}:{$filler}");
                }
            } catch (\LogicException) {
                /** close() released the blaster mid-emit — expected. */
            }

            return 'blasted';
        },
        static function (Context $x) use ($d, &$receivedD, &$noHolSeen, &$evDuringPending, $waitUntil, $onlyPrefixed): string {
            $waitUntil(static function () use ($d, &$receivedD, $onlyPrefixed): bool {
                return $d->inboundWhileOutboundPending() >= 5
                    && count($onlyPrefixed($receivedD, 'EV:')) >= 5;
            });
            $noHolSeen = $d->inboundWhileOutboundPending();
            $evDuringPending = count($onlyPrefixed($receivedD, 'EV:'));
            $d->close();

            return 'observed';
        },
    ]);
    $waitUntil(static function () use ($markerD): bool {
        return file_exists($markerD);
    });
});
$assert($noHolSeen >= 5, "D: NO-HOL — {$noHolSeen} inbound events delivered WHILE outbound was backed up (>= 5)");
$assert($evDuringPending >= 5, "D: inbound events kept arriving during outbound backpressure (saw {$evDuringPending})");
$assert(file_exists($markerD), 'D: the endpoint saw EOF and wrote its cleanup marker after close under backpressure');

/* ---- E) no busy-wake: the loop parks over an idle window ------------------------- */
$markerE = $markerPath();
$markers[] = $markerE;
$receivedE = [];
$wakeDelta = 0;
$idleTicks = 0;
new Runtime()->run(static function (Context $c) use (&$receivedE, &$wakeDelta, &$idleTicks, $markerE, $waitUntil, $onlyPrefixed): void {
    $d = Duplex::open($c, 'echo', Policy::lossless());
    $d->onEvent(static function (string $f) use (&$receivedE): void {
        $receivedE[] = $f;
    });
    $d->emit("events=3 drain_us=0 marker={$markerE}");
    $waitUntil(static function () use (&$receivedE): bool {
        return in_array('RDY', $receivedE, true);
    });
    $waitUntil(static function () use (&$receivedE, $onlyPrefixed): bool {
        return count($onlyPrefixed($receivedE, 'EV:')) >= 3;
    });

    /** Now idle: no outbound pending, endpoint quiet — the loop must park, not spin. */
    Time::sleep(0.005);
    $wakeBefore = $d->wakeCount();
    $ticks = 0;
    $c->parallel([
        static function (Context $x) use (&$ticks): int {
            for ($i = 0; $i < 30; $i++) {
                Time::sleep(0.001);
                $ticks++;
            }

            return $ticks;
        },
    ]);
    $wakeDelta = $d->wakeCount() - $wakeBefore;
    $idleTicks = $ticks;

    $d->close();
    $waitUntil(static function () use ($markerE): bool {
        return file_exists($markerE);
    });
});
$assert($idleTicks === 30, 'E: the ticker made full progress during the idle window (scheduler not starved)');
$assert($wakeDelta <= 3, "E: the loop PARKED during idle (no busy-wake): {$wakeDelta} wakes over ~30ms <= 3");

foreach ($markers as $path) {
    if (file_exists($path)) {
        unlink($path);
    }
}

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
