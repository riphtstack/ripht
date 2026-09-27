<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * REMOTE CALL — a cancellable request over the reactor, non-Consumer. `SocketTransport`
 * connects, writes, and PARKS reading the response while other fibers run; the
 * ambient context's deadline aborts an in-flight read as an event (client-abort).
 * Proven against a LOCAL fixture TCP server (a forked process) — no live calls.
 * Straight-line, no async/await.
 *
 * Run (from the ripht-php crate root):
 *   ./target/debug/run_php php/examples/remote_call.php
 *   composer -d php run example:remote_call
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Cancelled;
use Ripht\Contract\Completed;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\SocketTransport;

/**
 * Start a local fixture TCP server in a forked process: accept one connection,
 * read the request, optionally delay, echo `PONG:<request>`, close, hard-exit.
 *
 * @return array{0: int, 1: int} [pid, port]
 */
function remote_call_fixture(int $delayMs): array
{
    $server = stream_socket_server('tcp://127.0.0.1:0', $errno, $errstr);
    if ($server === false) {
        return [0, 0];
    }
    $name = stream_socket_get_name($server, false);
    $port = (int) substr((string) $name, (int) strrpos((string) $name, ':') + 1);

    $pid = pcntl_fork();
    if ($pid === 0) {
        $conn = stream_socket_accept($server, 5.0);
        if ($conn !== false) {
            $request = fread($conn, 4096);
            if ($delayMs > 0) {
                usleep($delayMs * 1000);
            }
            fwrite($conn, 'PONG:' . trim((string) $request));
            fclose($conn);
        }
        /** No PHP shutdown in the fixture fork. */
        posix_kill(posix_getpid(), SIGKILL);
    }
    fclose($server);

    return [$pid, $port];
}

/**
 * @return array{response: string, aborted: bool}
 */
function remote_call_demo(): array
{
    /** 1) A normal request returns the response over the reactor. */
    $response = '';
    [$okPid, $okPort] = remote_call_fixture(0);
    new Runtime()->run(static function (Context $c) use ($okPort, &$response): void {
        $results = $c->parallel([
            static fn (Context $x): array => new SocketTransport()->request(['host' => '127.0.0.1', 'port' => $okPort, 'body' => 'PING']),
        ]);
        $body = ($results[0] instanceof Completed && is_array($results[0]->value)) ? ($results[0]->value['body'] ?? '') : '';
        $response = is_string($body) ? $body : '';
    });
    pcntl_waitpid($okPid, $okStatus);

    /** 2) A slow endpoint under a tight deadline: the client aborts the in-flight read. */
    $aborted = false;
    [$slowPid, $slowPort] = remote_call_fixture(300);
    new Runtime()->run(static function (Context $c) use ($slowPort, &$aborted): void {
        $results = $c->withDeadline(0.03)->parallel([
            static fn (Context $x): array => new SocketTransport()->request(['host' => '127.0.0.1', 'port' => $slowPort, 'body' => 'PING']),
        ]);
        $aborted = $results[0] instanceof Cancelled;
    });
    posix_kill($slowPid, SIGKILL);
    pcntl_waitpid($slowPid, $slowStatus);

    return ['response' => $response, 'aborted' => $aborted];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(remote_call_demo(), JSON_PRETTY_PRINT), "\n";
}
