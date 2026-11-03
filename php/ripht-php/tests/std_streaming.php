<?php

declare(strict_types=1);

/**
 * Std streaming: stdin/stdout/stderr as opaque reactor handles, so `Io` works over
 * them non-blocking + backpressured, exactly as over a socket pair. Three proofs, all
 * driven by the stage runner's gate (`Check::StdStreaming` in tests/Runner), which
 * feeds stdin, reads stdout, and reads stderr:
 *
 *   1) stdout write — `Io::writeAll(Std::out(), MARKER)` puts the marker on the child's
 *      REAL process stdout (the gate finds it there).
 *   2) stdin read — the gate feeds bytes on stdin; `Io::read(Std::in())` PARKS and reads
 *      them back byte-exact.
 *   3) backpressure park — a 2 MiB `Io::writeAll(Std::err())` fills the pipe and PARKS
 *      on writable (the gate delays draining), while a concurrent ticker fiber keeps
 *      advancing; the full payload then arrives byte-exact on the child's REAL stderr.
 *   4) the floor's one handle — repeated `Std::out()` returns the request's one handle;
 *      once it is closed the id is unknown, and the next `Std::out()` is a new handle
 *      that writes `STD-REOPEN-OK` to the REAL stdout (the gate finds it there).
 *
 * Run (from php/ripht-php): `composer test`. The stage runner feeds stdin and leaves
 * stderr unread long enough for the write to park (`Check::StdStreaming`); a bare
 * `bin/ripht run` does neither.
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Io;
use Ripht\Native\Reactor;
use Ripht\Native\ReactorFault;
use Ripht\Outcome\Completed;
use Ripht\Runtime\Runtime;
use Ripht\Std;
use Ripht\Time;

/** Fixtures shared verbatim with the runner's gate (`Check::StdStreaming`). */
const STDIN_INPUT = 'STD-STDIN-INPUT-bytes';
const STDOUT_MARKER = 'STD-STDOUT-MARKER;';
const ERR_BEGIN = "STD-ERR-BEGIN\n";
const ERR_END = "\nSTD-ERR-END";
/** 2 MiB — above the largest native pipe capacity on every supported host. */
const PAYLOAD_LEN = 2 * 1024 * 1024;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * The deterministic byte pattern the gate regenerates and compares byte-exact:
 * `chr($i % 251)`. A repeated 0..250 block gives exactly that, and its sequential
 * run never contains the ASCII sentinels, so the gate can frame it safely.
 */
$block = '';
for ($i = 0; $i < 251; $i++) {
    $block .= chr($i);
}
$payload = substr(str_repeat($block, intdiv(PAYLOAD_LEN, 251) + 1), 0, PAYLOAD_LEN);
$framed = ERR_BEGIN . $payload . ERR_END;

/** The floor keeps the request's handle: repeated Std::out() hands back the one handle, never a fresh dup. */
$assert(Std::out() === Std::out(), 'Std::out() returns the request\'s one handle');
$assert(Std::in() !== Std::out(), 'each stream is a distinct handle');

$ticks = 0;
$writeDone = false;
$ticksAtWriteStart = -1;
$ticksAtWriteDone = -1;

$outcomes = new Runtime()->run(static function (Context $c) use (
    &$ticks,
    &$writeDone,
    &$ticksAtWriteStart,
    &$ticksAtWriteDone,
    $framed,
): array {
    $in = Std::in();
    $out = Std::out();
    $err = Std::err();

    return $c->parallel([
        /** 0) stdin reader: PARK on readable, read to EOF (the gate closes stdin). */
        static fn (Context $x): string => Io::readAll($in),

        /** 1) stdout marker writer: proves bytes reach the child's real stdout. */
        static fn (Context $x): int => Io::writeAll($out, STDOUT_MARKER),

        /**
         * 2) stderr backpressure writer: a 2 MiB writeAll that fills the pipe and
         *    PARKS on writable (the gate delays draining), recording the ticker
         *    before and after so the park's concurrency is provable, then signalling
         *    the ticker to stop.
         */
        static function (Context $x) use (&$ticks, &$writeDone, &$ticksAtWriteStart, &$ticksAtWriteDone, $err, $framed): int {
            $ticksAtWriteStart = $ticks;
            $written = Io::writeAll($err, $framed);
            $ticksAtWriteDone = $ticks;
            $writeDone = true;

            return $written;
        },

        /**
         * 3) ticker: advances on the reactor WHILE the writer is parked, stopping
         *    when the write completes — the carrier thread kept serving mid-write.
         */
        static function (Context $x) use (&$ticks, &$writeDone): int {
            while (!$writeDone) {
                Time::sleep(0.001);
                $ticks++;
            }

            return $ticks;
        },
    ]);
});

$stdinSeen = $outcomes[0] instanceof Completed ? $outcomes[0]->value : null;
$assert($stdinSeen === STDIN_INPUT, 'stdin read via Std::in() returned the exact bytes the gate fed');
$assert(
    $outcomes[1] instanceof Completed && $outcomes[1]->value === strlen(STDOUT_MARKER),
    'stdout marker written in full over Std::out()',
);
$assert(
    $outcomes[2] instanceof Completed && $outcomes[2]->value === strlen($framed),
    'stderr 2 MiB payload written in full over Std::err()',
);
$assert($outcomes[3] instanceof Completed, 'ticker fiber completed');
$assert(
    $ticksAtWriteStart >= 0 && $ticksAtWriteDone > $ticksAtWriteStart,
    "the ticker advanced DURING the parked stderr write (start={$ticksAtWriteStart}, done={$ticksAtWriteDone})",
);

/** 4) Closing the handle drops the floor's record; the next ask is a new, working handle. */
$reactor = new Reactor();
$closed = Std::out();
$reactor->close($closed);
try {
    $reactor->write($closed, '');
    $assert(false, 'a closed std handle is unknown');
} catch (ReactorFault $fault) {
    $assert(str_contains($fault->getMessage(), 'unknown_handle'), "a closed std handle is unknown ({$fault->getMessage()})");
}
$reopened = Std::out();
$assert($reopened !== $closed, 'Std::out() after a close is a new handle');
$assert(Std::out() === $reopened, 'the new handle is the request\'s one handle');
$reactor->write($reopened, "STD-REOPEN-OK\n");

/** Gate-visible sentinels, echoed to the real stdout after the marker. */
if ($stdinSeen === STDIN_INPUT) {
    echo "STD-STDIN-OK\n";
}
if ($ticksAtWriteStart >= 0 && $ticksAtWriteDone > $ticksAtWriteStart) {
    echo "STD-BACKPRESSURE-PARKED\n";
}
echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
    'backpressure_ticks' => $ticksAtWriteDone - $ticksAtWriteStart,
    'stdin_seen_len' => $stdinSeen === null ? 0 : strlen($stdinSeen),
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
