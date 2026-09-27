<?php

declare(strict_types=1);

/**
 * C6 — cancellable Transport over the reactor. A request connects (ripht_net_connect),
 * writes, and PARKS reading the response; the ambient context deadline cancels an
 * in-flight read as an event (client-abort). Proven against a LOCAL fixture TCP
 * server (a forked process) — no live calls.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c6_transport -- --test-threads=1
 *   ./target/debug/run_php php/tests/c6_transport.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Cancelled;
use Ripht\Contract\CancelCause;
use Ripht\Contract\Completed;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\SocketTransport;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * Start a local fixture TCP server in a forked process: accept one connection,
 * read the request, optionally delay, echo `PONG:<request>`, close, hard-exit.
 * Returns [pid, port] for the parent to connect to.
 *
 * @return array{0: int, 1: int}
 */
$startFixture = static function (int $delayMs) use ($assert): array {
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
            $req = fread($conn, 4096);
            if ($delayMs > 0) {
                usleep($delayMs * 1000);
            }
            fwrite($conn, 'PONG:' . trim((string) $req));
            fclose($conn);
        }
        /** No PHP shutdown in the fixture fork. */
        posix_kill(posix_getpid(), SIGKILL);
    }
    /** Parent's listener copy; the fixture child keeps its own. */
    fclose($server);

    return [$pid, $port];
};

/** 1) A fixture request returns: connect, write, park-read the response. */
[$pid1, $port1] = $startFixture(0);
$ok = new Runtime()->run(static fn (Context $c): array => $c->parallel([
    static fn (Context $x): array => new SocketTransport()->request(['host' => '127.0.0.1', 'port' => $port1, 'body' => 'PING']),
]));
pcntl_waitpid($pid1, $status1);
$assert(
    $ok[0] instanceof Completed && is_array($ok[0]->value) && ($ok[0]->value['body'] ?? '') === 'PONG:PING',
    'a fixture request returns the response over the reactor',
);

/**
 * 2) A deadline cancels an in-flight request: the fixture delays 300ms, the 30ms
 *    deadline fires first, and the parked read releases as Cancelled(Deadline).
 */
[$pid2, $port2] = $startFixture(300);
$t0 = hrtime(true);
$cancelled = new Runtime()->run(static fn (Context $c): array => $c->withDeadline(0.03)->parallel([
    static fn (Context $x): array => new SocketTransport()->request(['host' => '127.0.0.1', 'port' => $port2, 'body' => 'PING']),
]));
$elapsedMs = (hrtime(true) - $t0) / 1_000_000;
posix_kill($pid2, SIGKILL);
pcntl_waitpid($pid2, $status2);
$assert(
    $cancelled[0] instanceof Cancelled && $cancelled[0]->cause === CancelCause::Deadline,
    'a deadline cancels the in-flight request as Cancelled(Deadline)',
);
$assert($elapsedMs < 250.0, "the client aborted at the deadline (~30ms), not at the 300ms response (elapsed {$elapsedMs}ms)");

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
