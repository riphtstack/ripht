<?php

declare(strict_types=1);

/**
 * C10 (S4) — targeted I/O robustness: the loop-until-done guarantees a foundational
 * library owes. `Io::writeAll` delivers EVERY byte through backpressure (a single
 * `write` under-delivers on a full or non-blocking buffer); `Io::readAll` reassembles
 * to EOF; `Io::readExactly` collects a fixed length or throws on a short stream; the
 * `Clock` helpers scale `nowNs()`. Proven against a LOCAL fixture TCP server (a forked
 * process, plain sockets — it never touches the reactor) that drains SLOWLY, forcing
 * the parent's non-blocking send to hit backpressure and `writeAll` to park and resume.
 * No live calls.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c10_io_robustness -- --test-threads=1
 *   ./target/debug/run_php php/tests/c10_io_robustness.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Clock;
use Ripht\Contract\Context;
use Ripht\Io;
use Ripht\Net;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * Fork a local fixture TCP server: accept one connection, read EXACTLY `$bodyLen`
 * bytes (draining `$drainDelayUs` between 64 KiB reads to throttle the peer and
 * force backpressure on the writer), then echo back the first `$echoLen` bytes and
 * close. `$echoLen < $bodyLen` produces a short stream for the EOF-throw case.
 * Returns [pid, port]. Plain sockets only — the child never touches the reactor.
 *
 * @return array{0: int, 1: int}
 */
$startFixture = static function (int $bodyLen, int $echoLen, int $drainDelayUs) use ($assert): array {
    $server = stream_socket_server('tcp://127.0.0.1:0', $errno, $errstr);
    if ($server === false) {
        $assert(false, "fixture listen failed: {$errstr}");

        return [0, 0];
    }
    $name = stream_socket_get_name($server, false);
    $port = (int) substr((string) $name, (int) strrpos((string) $name, ':') + 1);

    $pid = pcntl_fork();
    if ($pid === 0) {
        $conn = stream_socket_accept($server, 5.0);
        if ($conn !== false) {
            stream_set_blocking($conn, true);
            $got = '';
            while (strlen($got) < $bodyLen) {
                $want = min(65536, $bodyLen - strlen($got));
                $chunk = fread($conn, $want);
                if ($chunk === false || $chunk === '') {
                    /** Peer closed early — echo whatever arrived. */
                    break;
                }
                $got .= $chunk;
                if ($drainDelayUs > 0) {
                    usleep($drainDelayUs);
                }
            }
            $out = substr($got, 0, $echoLen);
            $sent = 0;
            while ($sent < strlen($out)) {
                $n = fwrite($conn, substr($out, $sent));
                if ($n === false || $n === 0) {
                    break;
                }
                $sent += $n;
            }
            fclose($conn);
        }
        /** No PHP shutdown in the fixture fork. */
        posix_kill(posix_getpid(), SIGKILL);
    }
    /** Parent's listener copy; the fixture child keeps its own. */
    fclose($server);

    return [$pid, $port];
};

/** A byte-exact, non-trivial payload of `$len` bytes (deterministic, non-repeating enough to catch reorder/loss). */
$makePayload = static function (int $len): string {
    $block = '';
    for ($i = 0; strlen($block) < $len; $i++) {
        $block .= sprintf('%08x|the quick brown fox jumps over the lazy dog|', $i);
    }

    return substr($block, 0, $len);
};

/** Drive one client work through the host on a real socket to a fresh fixture. */
$run = static function (callable $work): void {
    new Runtime()->run(static fn (Context $c): array => $c->parallel([$work]));
};

/**
 * 1) writeAll delivers EVERY byte under backpressure; readAll reassembles to EOF.
 *    2 MiB body >> the socket buffer, and the fixture drains slowly, so the
 *    non-blocking send returns partial counts and writeAll parks and resumes. A
 *    single write could not have delivered 2 MiB into a ~128 KiB buffer, so a
 *    byte-exact 2 MiB round-trip IS the proof the loop closed the hole.
 */
$body1 = $makePayload(2 * 1024 * 1024);
[$pid1, $port1] = $startFixture(strlen($body1), strlen($body1), 200);
$run(static function (Context $x) use ($assert, $body1, $port1): void {
    $h = Net::connect('127.0.0.1', $port1);
    try {
        $written = Io::writeAll($h, $body1);
        $assert($written === strlen($body1), "writeAll returns the full length ({$written} of " . strlen($body1) . ')');
        $echo = Io::readAll($h);
        $assert($echo === $body1, 'readAll reassembles the 2 MiB payload byte-exact under backpressure');
    } catch (\Throwable $e) {
        $assert(false, 'case 1 threw: ' . $e->getMessage());
    } finally {
        Scheduler::current()->closeHandle($h);
    }
});
pcntl_waitpid($pid1, $status1);

/** 2) readExactly collects a fixed length across several parks (no over- or under-read). */
$body2 = $makePayload(256 * 1024);
[$pid2, $port2] = $startFixture(strlen($body2), strlen($body2), 100);
$run(static function (Context $x) use ($assert, $body2, $port2): void {
    $h = Net::connect('127.0.0.1', $port2);
    try {
        Io::writeAll($h, $body2);
        $exact = Io::readExactly($h, strlen($body2));
        $assert($exact === $body2, 'readExactly returns exactly the requested bytes, byte-exact');
    } catch (\Throwable $e) {
        $assert(false, 'case 2 threw: ' . $e->getMessage());
    } finally {
        Scheduler::current()->closeHandle($h);
    }
});
pcntl_waitpid($pid2, $status2);

/** 3) readExactly throws on EOF before the requested length (short stream is a real error). */
$body3 = $makePayload(64 * 1024);
/** Fixture echoes back only half, then closes. */
$echo3 = 32 * 1024;
[$pid3, $port3] = $startFixture(strlen($body3), $echo3, 0);
$run(static function (Context $x) use ($assert, $body3, $echo3, $port3): void {
    $h = Net::connect('127.0.0.1', $port3);
    try {
        Io::writeAll($h, $body3);
        try {
            Io::readExactly($h, strlen($body3));
            $assert(false, 'readExactly should have thrown on EOF before the requested length');
        } catch (\RuntimeException $e) {
            $assert(
                str_contains($e->getMessage(), 'EOF') && str_contains($e->getMessage(), (string) strlen($body3)),
                'readExactly EOF error names bytes-got vs wanted: ' . $e->getMessage(),
            );
        }
    } catch (\Throwable $e) {
        $assert(false, 'case 3 setup threw: ' . $e->getMessage());
    } finally {
        Scheduler::current()->closeHandle($h);
    }
});
pcntl_waitpid($pid3, $status3);

/** 4) readExactly guards a negative length before it ever touches a handle. */
try {
    Io::readExactly(0, -1);
    $assert(false, 'readExactly should reject a negative length');
} catch (\RuntimeException $e) {
    $assert(str_contains($e->getMessage(), 'non-negative'), 'readExactly rejects a negative length: ' . $e->getMessage());
}

/** 5) Clock helpers scale nowNs() consistently and elapsed advances monotonically. */
$startNs = Clock::nowNs();
$nowSeconds = Clock::now();
$assert(abs($nowSeconds - $startNs / 1_000_000_000.0) < 0.001, 'Clock::now() is nowNs() in seconds');
/** ~2ms of real elapsed time. */
usleep(2000);
$elapsedNs = Clock::elapsedNs($startNs);
$assert($elapsedNs > 0, "Clock::elapsedNs advances after a delay (got {$elapsedNs}ns)");
$assert(abs(Clock::elapsed($startNs) - $elapsedNs / 1_000_000_000.0) < 0.001, 'Clock::elapsed() is elapsedNs() in seconds');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
