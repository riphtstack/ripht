<?php

declare(strict_types=1);

/**
 * Outbound `Net::connect` against servers in this same process — no fork, so the
 * stage runs on every platform the floor serves. The server side uses PHP's own
 * stream sockets and never touches the reactor; it polls them with a zero-timeout
 * `stream_select` and yields between polls with `Time::sleep`, so it shares the
 * scheduler with the client unit instead of blocking it.
 *
 *   1) echo: connect, `Io::writeAll`, the server accepts and echoes, `Io::read`
 *      collects the same bytes.
 *   2) a closed port: the refusal surfaces as the adapter's `ReactorFault`
 *      carrying `connect_failed:`. A refused loopback connect can take about 2 s
 *      to report on Windows, so this case has no deadline.
 *   3) a silent server: the server accepts and never answers; a 100 ms deadline
 *      releases the parked read as `Cancelled(Deadline)`.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/net_local.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Io;
use Ripht\Native\ReactorFault;
use Ripht\Net;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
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

/** How long a server poll loop waits before it gives up. */
const SERVER_PATIENCE_SECONDS = 5.0;

/**
 * A listening socket on `127.0.0.1` with a kernel-chosen port.
 *
 * @return array{0: resource, 1: int}
 */
$listen = static function (): array {
    $server = stream_socket_server('tcp://127.0.0.1:0', $errno, $errstr);
    if ($server === false) {
        throw new RuntimeException("listen failed: {$errstr}");
    }
    $name = (string) stream_socket_get_name($server, false);

    return [$server, (int) substr($name, (int) strrpos($name, ':') + 1)];
};

/** Whether `$stream` is readable right now, without blocking. */
$ready = static function ($stream): bool {
    $read = [$stream];
    $write = null;
    $except = null;

    return stream_select($read, $write, $except, 0) === 1;
};

/**
 * Accepts one connection on `$server`, yielding to the scheduler until one is
 * pending.
 *
 * @param resource $server
 * @return resource
 */
$accept = static function ($server) use ($ready) {
    $started = hrtime(true);
    while (!$ready($server)) {
        if ((hrtime(true) - $started) / 1e9 > SERVER_PATIENCE_SECONDS) {
            throw new RuntimeException('no connection arrived');
        }
        Time::sleep(0.002);
    }
    $connection = stream_socket_accept($server, 0.0);
    if ($connection === false) {
        throw new RuntimeException('accept failed');
    }

    return $connection;
};

/**
 * 1) The server unit accepts, reads the whole request as it arrives, and echoes
 *    it; the client unit writes it with `Io::writeAll` and reads the echo back
 *    with `Io::read`.
 */
$request = str_repeat('net_local echo|', 64);
[$echoServer, $echoPort] = $listen();
$echo = new Runtime()->run(static fn (Context $c): array => $c->withDeadline(SERVER_PATIENCE_SECONDS)->parallel([
    static function (Context $x) use ($echoPort, $request): string {
        $handle = Net::connect('127.0.0.1', $echoPort);
        try {
            Io::writeAll($handle, $request);
            $echoed = '';
            while (strlen($echoed) < strlen($request)) {
                $chunk = Io::read($handle);
                if ($chunk === '') {
                    break;
                }
                $echoed .= $chunk;
            }

            return $echoed;
        } finally {
            Scheduler::current()->closeHandle($handle);
        }
    },
    static function (Context $x) use ($accept, $echoServer, $ready, $request): int {
        $connection = $accept($echoServer);
        stream_set_blocking($connection, false);
        $received = '';
        $started = hrtime(true);
        while (strlen($received) < strlen($request)) {
            if ((hrtime(true) - $started) / 1e9 > SERVER_PATIENCE_SECONDS) {
                throw new RuntimeException('the request never arrived');
            }
            if (!$ready($connection)) {
                Time::sleep(0.002);

                continue;
            }
            $chunk = fread($connection, 65536);
            if ($chunk === false || ($chunk === '' && feof($connection))) {
                break;
            }
            $received .= $chunk;
        }
        stream_set_blocking($connection, true);
        $sent = fwrite($connection, $received);
        fclose($connection);

        return (int) $sent;
    },
]));
fclose($echoServer);
$assert(
    $echo[0] instanceof Completed && $echo[0]->value === $request,
    'the echo returns the request byte-exact (' . $echo[0]->status->name . ')',
);
$assert(
    $echo[1] instanceof Completed && $echo[1]->value === strlen($request),
    'the server echoed every request byte (' . $echo[1]->status->name . ')',
);

/** 2) A port with no listener: bound, then closed, so nothing accepts on it. */
[$closedServer, $closedPort] = $listen();
fclose($closedServer);
$refused = new Runtime()->run(static fn (Context $c): array => $c->parallel([
    static function (Context $x) use ($closedPort): string {
        try {
            Net::connect('127.0.0.1', $closedPort);
        } catch (ReactorFault $fault) {
            return $fault->getMessage();
        }

        return 'connected';
    },
]));
$refusal = $refused[0] instanceof Completed && is_string($refused[0]->value) ? $refused[0]->value : '';
$assert(
    str_starts_with($refusal, 'net_connect_result: connect_failed: '),
    "a closed port refuses with ReactorFault(net_connect_result: connect_failed: …) (got '{$refusal}')",
);

/**
 * 3) The server accepts and stays silent; the client's read parks until the
 *    100 ms deadline releases it.
 */
[$silentServer, $silentPort] = $listen();
/** The accepted connection, held here so it stays open after the unit is cancelled. */
$held = new ArrayObject();
$started = hrtime(true);
$silent = new Runtime()->run(static fn (Context $c): array => $c->withDeadline(0.1)->parallel([
    static function (Context $x) use ($silentPort): string {
        $handle = Net::connect('127.0.0.1', $silentPort);
        try {
            return Io::read($handle);
        } finally {
            Scheduler::current()->closeHandle($handle);
        }
    },
    static function (Context $x) use ($accept, $held, $silentServer): void {
        $held[] = $accept($silentServer);
        Time::sleep(SERVER_PATIENCE_SECONDS);
    },
]));
$silentMs = (hrtime(true) - $started) / 1_000_000;
$assert(count($held) === 1, 'the silent server accepted the connection');
foreach ($held as $connection) {
    fclose($connection);
}
fclose($silentServer);
$assert(
    $silent[0] instanceof Cancelled && $silent[0]->cause === CancelCause::Deadline,
    'a read from a silent server releases on the deadline as Cancelled(Deadline) (' . $silent[0]->status->name . ')',
);
$assert($silentMs < 1_000.0, "the deadline released the read promptly (elapsed {$silentMs}ms)");

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
