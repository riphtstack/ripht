<?php

declare(strict_types=1);

/**
 * Targeted I/O robustness: the loop-until-done guarantees a foundational
 * library owes. `Io::writeAll` delivers EVERY byte through backpressure (a single
 * `write` under-delivers on a full or non-blocking buffer); `Io::readAll` reassembles
 * to EOF; `Io::readExactly` collects a fixed length or throws on a short stream; the
 * `Clock` helpers scale `nowNs()`. Proven against a LOCAL fixture TCP server in a
 * sibling fiber (plain sockets — it never touches the reactor) that drains SLOWLY,
 * forcing the client's non-blocking send to hit backpressure and `writeAll` to park and resume.
 * No live calls.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/io_robustness.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Clock;
use Ripht\Contract\Context;
use Ripht\Io;
use Ripht\Net;
use Ripht\Outcome\Completed;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

const IO_FIXTURE_PATIENCE_SECONDS = 8.0;

/** @return array{0: resource, 1: int} */
$listen = static function (): array {
    $server = stream_socket_server('tcp://127.0.0.1:0', $errno, $errstr);
    if ($server === false) {
        throw new RuntimeException("fixture listen failed: {$errstr}");
    }

    $name = (string) stream_socket_get_name($server, false);

    return [$server, (int) substr($name, (int) strrpos($name, ':') + 1)];
};

$readable = static function ($stream): bool {
    $read = [$stream];
    $write = null;
    $except = null;

    return stream_select($read, $write, $except, 0) === 1;
};

$writable = static function ($stream): bool {
    $read = null;
    $write = [$stream];
    $except = null;

    return stream_select($read, $write, $except, 0) === 1;
};

$accept = static function ($server) use ($readable) {
    $started = hrtime(true);
    while (!$readable($server)) {
        if ((hrtime(true) - $started) / 1e9 > IO_FIXTURE_PATIENCE_SECONDS) {
            throw new RuntimeException('no fixture connection arrived');
        }
        Time::sleep(0.002);
    }
    $connection = stream_socket_accept($server, 0.0);
    if ($connection === false) {
        throw new RuntimeException('fixture accept failed');
    }

    return $connection;
};

/** @return array{received: int, sent: int} */
$serve = static function ($server, int $bodyLen, int $echoLen, int $drainDelayUs) use ($accept, $readable, $writable): array {
    $connection = $accept($server);
    try {
        stream_set_blocking($connection, false);
        $received = '';
        $started = hrtime(true);
        while (strlen($received) < $bodyLen) {
            if ((hrtime(true) - $started) / 1e9 > IO_FIXTURE_PATIENCE_SECONDS) {
                throw new RuntimeException('the fixture request never arrived');
            }
            if (!$readable($connection)) {
                Time::sleep(0.002);

                continue;
            }
            $chunk = fread($connection, min(65536, $bodyLen - strlen($received)));
            if ($chunk === false || ($chunk === '' && feof($connection))) {
                throw new RuntimeException('the fixture request ended early');
            }
            if ($chunk === '') {
                Time::sleep(0.002);

                continue;
            }
            $received .= $chunk;
            if ($drainDelayUs > 0) {
                Time::sleep($drainDelayUs / 1_000_000);
            }
        }

        $output = substr($received, 0, $echoLen);
        $sent = 0;
        $started = hrtime(true);
        while ($sent < strlen($output)) {
            if ((hrtime(true) - $started) / 1e9 > IO_FIXTURE_PATIENCE_SECONDS) {
                throw new RuntimeException('the fixture response never drained');
            }
            if (!$writable($connection)) {
                Time::sleep(0.002);

                continue;
            }
            $written = fwrite($connection, substr($output, $sent));
            if ($written === false) {
                throw new RuntimeException('the fixture response write failed');
            }
            if ($written === 0) {
                Time::sleep(0.002);

                continue;
            }
            $sent += $written;
        }

        return ['received' => strlen($received), 'sent' => $sent];
    } finally {
        fclose($connection);
    }
};

/** A byte-exact, non-trivial payload of `$len` bytes (deterministic, non-repeating enough to catch reorder/loss). */
$makePayload = static function (int $len): string {
    $block = '';
    for ($i = 0; strlen($block) < $len; $i++) {
        $block .= sprintf('%08x|the quick brown fox jumps over the lazy dog|', $i);
    }

    return substr($block, 0, $len);
};

/**
 * @param callable(Context, int): void $work
 * @return list<\Ripht\Contract\Completion>
 */
$run = static function (int $bodyLen, int $echoLen, int $drainDelayUs, callable $work) use ($listen, $serve): array {
    [$server, $port] = $listen();
    try {
        return new Runtime()->run(static fn (Context $c): array => $c->withDeadline(IO_FIXTURE_PATIENCE_SECONDS)->parallel([
            static fn (Context $x): mixed => $work($x, $port),
            static fn (Context $x): array => $serve($server, $bodyLen, $echoLen, $drainDelayUs),
        ]));
    } finally {
        fclose($server);
    }
};

/**
 * 1) writeAll delivers EVERY byte under backpressure; readAll reassembles to EOF.
 *    2 MiB body >> the socket buffer, and the fixture drains slowly, so the
 *    non-blocking send returns partial counts and writeAll parks and resumes. A
 *    single write could not have delivered 2 MiB into a ~128 KiB buffer, so a
 *    byte-exact 2 MiB round-trip IS the proof the loop delivers every byte.
 */
$body1 = $makePayload(2 * 1024 * 1024);
$case1 = $run(strlen($body1), strlen($body1), 200, static function (Context $x, int $port) use ($assert, $body1): void {
    $h = Net::connect('127.0.0.1', $port);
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
$assert(
    $case1[1] instanceof Completed
        && is_array($case1[1]->value)
        && $case1[1]->value === ['received' => strlen($body1), 'sent' => strlen($body1)],
    'the non-blocking fixture received and echoed every case 1 byte',
);

/** 2) readExactly collects a fixed length across several parks (no over- or under-read). */
$body2 = $makePayload(256 * 1024);
$case2 = $run(strlen($body2), strlen($body2), 100, static function (Context $x, int $port) use ($assert, $body2): void {
    $h = Net::connect('127.0.0.1', $port);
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
$assert(
    $case2[1] instanceof Completed
        && is_array($case2[1]->value)
        && $case2[1]->value === ['received' => strlen($body2), 'sent' => strlen($body2)],
    'the non-blocking fixture received and echoed every case 2 byte',
);

/** 3) readExactly throws on EOF before the requested length (short stream is a real error). */
$body3 = $makePayload(64 * 1024);
/** Fixture echoes back only half, then closes. */
$echo3 = 32 * 1024;
$case3 = $run(strlen($body3), $echo3, 0, static function (Context $x, int $port) use ($assert, $body3): void {
    $h = Net::connect('127.0.0.1', $port);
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
$assert(
    $case3[1] instanceof Completed
        && is_array($case3[1]->value)
        && $case3[1]->value === ['received' => strlen($body3), 'sent' => $echo3],
    'the non-blocking fixture sent the configured short case 3 response',
);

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
