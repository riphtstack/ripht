<?php

declare(strict_types=1);

/**
 * The general bidirectional duplex channel: a PERSISTENT PHP<->Rust channel
 * over ONE reactor handle to a NAMED Rust endpoint, with TWO INDEPENDENT framed streams
 * (outbound commands + inbound events) multiplexed on the single-owner loop. Driven
 * against the test host's `echo` endpoint (`tests/bin/test-host`), which acks each
 * command, steadily emits events, can drain slowly, can emit-before-reading, and touches
 * a cleanup marker on EOF.
 *
 * Seven proofs:
 *   A) emit->endpoint + endpoint->PHP — commands are acked, all events arrive in order,
 *      plus observable close (the endpoint sees EOF + writes its marker, the PHP hook fires).
 *   B) coalesce-latest drops stale — a fast blast over a slow endpoint collapses to the
 *      LATEST command, never a blocked fiber.
 *   C) lossless delivers ALL N in order — the contrast to (B) under the same pressure.
 *   D) NO-HOL — inbound events keep being delivered WHILE outbound is backed up.
 *   E) no busy-wake — over an idle window the loop PARKS (a ticker makes full progress
 *      and the loop's wake count stays flat).
 *   F) large-frame park-and-resume — ONE outbound frame larger than the socket buffer is
 *      delivered byte-exact by the non-blocking php_end (partial write + park + resume),
 *      while inbound events flow and a sibling ticker advances (no carrier stall). A
 *      Windows loopback send is taken whole even at 32 MiB, so where the frame never
 *      backs up there the park checks report skipped and the byte-exact checks still run.
 *   G) heap-flat on a long-lived scope — a finished duplex withdraws its reap hook, so 1000
 *      duplexes opened and finished on one scope after a 200-duplex warm-up grow the heap by
 *      at most 64 KiB.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   tests/bin/test-host tests/duplex.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\EmitOnClosed;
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
$markerPath = static fn (): string => sys_get_temp_dir() . '/' . uniqid('ripht_duplex_', true) . '.marker';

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
$closedEmit = null;
new Runtime()->run(static function (Context $c) use (&$receivedD, &$noHolSeen, &$evDuringPending, &$closedEmit, $markerD, $waitUntil, $onlyPrefixed): void {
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
        static function (Context $x) use ($d, $filler, &$closedEmit): string {
            try {
                for ($i = 0; $i < 200; $i++) {
                    $d->emit("CMD:{$i}:{$filler}");
                }
            } catch (EmitOnClosed $refusal) {
                $closedEmit = $refusal->getMessage();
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
$assert($closedEmit === 'Duplex::emit on a closed channel', 'D: a blocked emitter receives typed EmitOnClosed');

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

/* ---- F) large single frame > SO_SNDBUF: park-and-resume, no carrier stall -------- */
/**
 * The DEFINITIVE proof of the non-blocking php_end: ONE outbound frame far larger
 * than the AF_UNIX socketpair's combined send+receive buffer (1 MiB — the macOS
 * socketpair buffer is a few KiB, Linux's default is ~208 KiB each way, so 1 MiB cannot
 * fit either). The single-owner loop's one-step `fdWrite` therefore CANNOT complete the
 * frame in one syscall:
 *   - On a BLOCKING php_end that one `send` would BLOCK the carrier thread until the
 *     endpoint drained the whole megabyte — a head-of-line stall freezing every other
 *     fiber (no inbound delivered while pending, no ticker progress).
 *   - On the non-blocking php_end the loop writes the fragment that fits, PARKS on
 *     writable, and RESUMES across wakes while the endpoint drains concurrently — so
 *     inbound events keep arriving and a sibling ticker keeps advancing the whole time.
 * The endpoint drains SLOWLY (4 KiB/cycle with a per-cycle sleep) and interleaves 20
 * inbound events, exactly the "concurrent reader draining while the writer parks" shape
 * of the std_streaming backpressure test. Asserts the megabyte arrives BYTE-EXACT (the endpoint
 * acks the full body back), that inbound flowed while outbound was backed up, and that a
 * concurrent ticker advanced before the frame finished — the no-carrier-stall proof.
 */
$markerF = $markerPath();
$markers[] = $markerF;
$bigLen = 1048576;
$bigBody = str_repeat('Q', $bigLen);
$receivedF = [];
$noHolF = 0;
$ticksWhileBackedUp = 0;
$bigAck = '';
new Runtime()->run(static function (Context $c) use (&$receivedF, &$noHolF, &$ticksWhileBackedUp, &$bigAck, $bigBody, $markerF, $waitUntil, $onlyPrefixed): void {
    $d = Duplex::open($c, 'echo', Policy::lossless(outboundCapacity: 2));
    $d->onEvent(static function (string $f) use (&$receivedF): void {
        $receivedF[] = $f;
    });
    /** Slow concurrent drain + interleaved events: outbound backs up while inbound flows. */
    $d->emit("events=20 drain_us=300 marker={$markerF}");
    $waitUntil(static function () use (&$receivedF): bool {
        return in_array('RDY', $receivedF, true);
    });

    /**
     * The blaster emits ONE megabyte frame (never parks — the FIFO admits it); the loop
     * fiber drains it across many writable wakes. The observer ticks INDEPENDENTLY and
     * snapshots its OWN tick count the FIRST time enough inbound has arrived while the big
     * frame is STILL backed up ({@see inboundWhileOutboundPending} >= 5). On a blocking
     * php_end that window never comes — the carrier is frozen inside the one `send`, no
     * inbound is delivered while pending, and the snapshot stays zero; on the non-blocking
     * php_end both the inbound counter and the sibling-fiber tick snapshot climb.
     */
    $c->parallel([
        static function (Context $x) use ($d, $bigBody): string {
            $d->emit($bigBody);

            return 'blasted';
        },
        static function (Context $x) use ($d, &$receivedF, &$noHolF, &$ticksWhileBackedUp, &$bigAck, $onlyPrefixed): string {
            $ticks = 0;
            $snapshot = null;
            for ($i = 0; $i < 500; $i++) {
                Time::sleep(0.002);
                $ticks++;
                if ($snapshot === null && $d->inboundWhileOutboundPending() >= 5) {
                    $snapshot = $ticks;
                }
                $acks = $onlyPrefixed($receivedF, 'ACK:');
                if ($acks !== []) {
                    $bigAck = $acks[array_key_last($acks)];
                    break;
                }
            }
            $noHolF = $d->inboundWhileOutboundPending();
            $ticksWhileBackedUp = $snapshot ?? 0;

            return 'observed';
        },
    ]);
    $d->close();
    $waitUntil(static function () use ($markerF): bool {
        return file_exists($markerF);
    });
});
$assert(str_starts_with($bigAck, 'ACK:'), 'F: the endpoint acked the large (> SO_SNDBUF) frame');
$assert(strlen($bigAck) === 4 + $bigLen, 'F: the large frame arrived INTACT (ack length = 4 + ' . $bigLen . ')');
$assert(substr($bigAck, 4) === $bigBody, 'F: the large frame content is byte-exact end to end');
$skipped = [];
if (PHP_OS_FAMILY === 'Windows' && $noHolF === 0 && $ticksWhileBackedUp === 0) {
    $skipped[] = 'F park-and-resume: this host takes the whole frame in one non-blocking send, so it never backs up';
} else {
    $assert($noHolF >= 5, "F: park-and-resume — {$noHolF} inbound events delivered WHILE the > SO_SNDBUF frame was backed up (>= 5)");
    $assert($ticksWhileBackedUp >= 1, "F: a sibling fiber advanced WHILE the writer's frame was backed up ({$ticksWhileBackedUp} ticks >= 1; zero means a blocked carrier)");
}

/* ---- G) finished duplexes do not accumulate on a long-lived scope ---------------- */
$growthG = new Runtime()->run(static function (Context $c): int {
    $cycle = static function (int $count) use ($c): void {
        for ($i = 0; $i < $count; $i++) {
            $d = Duplex::open($c, 'echo', Policy::lossless());
            $d->emit('events=0 drain_us=0');
            $d->finish();
        }
    };
    $cycle(200);
    gc_collect_cycles();
    $before = memory_get_usage();
    $cycle(1000);
    gc_collect_cycles();

    return memory_get_usage() - $before;
});
$assert($growthG <= 65_536, "G: 1000 finished duplexes on one scope grew the heap by {$growthG} bytes (<= 64 KiB)");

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
