<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * REMOTE CALL — a cancellable request over the reactor. `SocketTransport`
 * connects, writes, and PARKS reading the response while other fibers run; the
 * ambient context's deadline aborts an in-flight read as an event (client-abort).
 * Proven against a LOCAL fixture TCP server in a sibling fiber — no live calls.
 * Straight-line, no async/await.
 *
 * Run (from php/ripht-php):
 *   bin/ripht run examples/remote_call.php
 *   composer run example:remote_call
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\Completed;
use Ripht\Runtime\Runtime;
use Ripht\SocketTransport;
use Ripht\Time;

const REMOTE_CALL_PATIENCE_SECONDS = 5.0;

/** @return array{0: resource, 1: int} */
function remote_call_fixture(): array
{
    $server = stream_socket_server('tcp://127.0.0.1:0', $errno, $errstr);
    if ($server === false) {
        throw new \RuntimeException("fixture listen failed: {$errstr}");
    }
    $name = (string) stream_socket_get_name($server, false);

    return [$server, (int) substr($name, (int) strrpos($name, ':') + 1)];
}

/** @param resource $stream */
function remote_call_readable($stream): bool
{
    $read = [$stream];
    $write = null;
    $except = null;

    return stream_select($read, $write, $except, 0) === 1;
}

/**
 * @param resource $server
 * @return resource
 */
function remote_call_accept($server)
{
    $started = hrtime(true);
    while (!remote_call_readable($server)) {
        if ((hrtime(true) - $started) / 1e9 > REMOTE_CALL_PATIENCE_SECONDS) {
            throw new \RuntimeException('no fixture connection arrived');
        }
        Time::sleep(0.002);
    }
    $connection = stream_socket_accept($server, 0.0);
    if ($connection === false) {
        throw new \RuntimeException('fixture accept failed');
    }

    return $connection;
}

/** @param resource $server */
function remote_call_serve($server, int $delayMs): string
{
    $connection = remote_call_accept($server);
    try {
        stream_set_blocking($connection, false);
        $request = '';
        $started = hrtime(true);
        while (strlen($request) < 4) {
            if ((hrtime(true) - $started) / 1e9 > REMOTE_CALL_PATIENCE_SECONDS) {
                throw new \RuntimeException('the fixture request never arrived');
            }
            if (!remote_call_readable($connection)) {
                Time::sleep(0.002);

                continue;
            }
            $chunk = fread($connection, 4 - strlen($request));
            if ($chunk === false || ($chunk === '' && feof($connection))) {
                throw new \RuntimeException('the fixture request ended early');
            }
            $request .= $chunk;
        }
        if ($delayMs > 0) {
            Time::sleep($delayMs / 1000);
        }
        $response = 'PONG:' . trim($request);
        if (fwrite($connection, $response) !== strlen($response)) {
            throw new \RuntimeException('the fixture response was short');
        }

        return $request;
    } finally {
        fclose($connection);
    }
}

/**
 * @return array{response: string, aborted: bool}
 */
function remote_call_demo(): array
{
    /** 1) A normal request returns the response over the reactor. */
    [$okServer, $okPort] = remote_call_fixture();
    try {
        $results = new Runtime()->run(static fn (Context $c): array => $c->parallel([
            static fn (Context $x): array => new SocketTransport()->request(['host' => '127.0.0.1', 'port' => $okPort, 'body' => 'PING']),
            static fn (Context $x): string => remote_call_serve($okServer, 0),
        ]));
    } finally {
        fclose($okServer);
    }
    $responseOutcome = is_array($results) ? ($results[0] ?? null) : null;
    $body = ($responseOutcome instanceof Completed && is_array($responseOutcome->value)) ? ($responseOutcome->value['body'] ?? '') : '';
    $response = is_string($body) ? $body : '';

    /** 2) A slow endpoint under a tight deadline: the client aborts the in-flight read. */
    [$slowServer, $slowPort] = remote_call_fixture();
    try {
        $slow = new Runtime()->run(static fn (Context $c): array => $c->withDeadline(0.03)->parallel([
            static fn (Context $x): array => new SocketTransport()->request(['host' => '127.0.0.1', 'port' => $slowPort, 'body' => 'PING']),
            static fn (Context $x): string => remote_call_serve($slowServer, 300),
        ]));
    } finally {
        fclose($slowServer);
    }

    $slowOutcome = is_array($slow) ? ($slow[0] ?? null) : null;

    return ['response' => $response, 'aborted' => $slowOutcome instanceof Cancelled];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(remote_call_demo(), JSON_PRETTY_PRINT), "\n";
}
