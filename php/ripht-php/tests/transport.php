<?php

declare(strict_types=1);

/**
 * Cancellable Transport over the reactor. A request connects (ripht_net_connect),
 * writes, and PARKS reading the response; the ambient context deadline cancels an
 * in-flight read as an event (client-abort). Proven against a LOCAL fixture TCP
 * server in a sibling fiber — no live calls.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/transport.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\Completed;
use Ripht\Runtime\Runtime;
use Ripht\SocketTransport;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

const FIXTURE_PATIENCE_SECONDS = 5.0;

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

$accept = static function ($server) use ($readable) {
    $started = hrtime(true);
    while (!$readable($server)) {
        if ((hrtime(true) - $started) / 1e9 > FIXTURE_PATIENCE_SECONDS) {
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

$serve = static function ($server, int $delayMs) use ($accept, $readable): string {
    $connection = $accept($server);
    try {
        stream_set_blocking($connection, false);
        $request = '';
        $started = hrtime(true);
        while (strlen($request) < 4) {
            if ((hrtime(true) - $started) / 1e9 > FIXTURE_PATIENCE_SECONDS) {
                throw new RuntimeException('the fixture request never arrived');
            }
            if (!$readable($connection)) {
                Time::sleep(0.002);

                continue;
            }
            $chunk = fread($connection, 4 - strlen($request));
            if ($chunk === false || ($chunk === '' && feof($connection))) {
                throw new RuntimeException('the fixture request ended early');
            }
            $request .= $chunk;
        }
        if ($delayMs > 0) {
            Time::sleep($delayMs / 1000);
        }
        $response = 'PONG:' . trim($request);
        if (fwrite($connection, $response) !== strlen($response)) {
            throw new RuntimeException('the fixture response was short');
        }

        return $request;
    } finally {
        fclose($connection);
    }
};

/** 1) A fixture request returns: connect, write, park-read the response. */
[$server1, $port1] = $listen();
try {
    $ok = new Runtime()->run(static fn (Context $c): array => $c->parallel([
        static fn (Context $x): array => new SocketTransport()->request(['host' => '127.0.0.1', 'port' => $port1, 'body' => 'PING']),
        static fn (Context $x): string => $serve($server1, 0),
    ]));
} finally {
    fclose($server1);
}
$assert(
    $ok[0] instanceof Completed && is_array($ok[0]->value) && ($ok[0]->value['body'] ?? '') === 'PONG:PING',
    'a fixture request returns the response over the reactor',
);
$assert($ok[1] instanceof Completed && $ok[1]->value === 'PING', 'the fixture server received the whole request');

/**
 * 2) A deadline cancels an in-flight request: the fixture delays 6s, the 1s
 *    deadline fires first, and the parked read releases as Cancelled(Deadline).
 */
[$server2, $port2] = $listen();
$t0 = hrtime(true);
try {
    $cancelled = new Runtime()->run(static fn (Context $c): array => $c->withDeadline(1.0)->parallel([
        static fn (Context $x): array => new SocketTransport()->request(['host' => '127.0.0.1', 'port' => $port2, 'body' => 'PING']),
        static fn (Context $x): string => $serve($server2, 6_000),
    ]));
} finally {
    fclose($server2);
}
$elapsedMs = (hrtime(true) - $t0) / 1_000_000;
$assert(
    $cancelled[0] instanceof Cancelled && $cancelled[0]->cause === CancelCause::Deadline,
    'a deadline cancels the in-flight request as Cancelled(Deadline)',
);
$assert($elapsedMs < 3_000.0, "the client aborted at the deadline (~1s), not at the 6s response (elapsed {$elapsedMs}ms)");

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
