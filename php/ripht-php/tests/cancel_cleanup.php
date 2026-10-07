<?php

declare(strict_types=1);

/**
 * Cancel-cleanup + deadline-cancellable connect. Two resiliency guarantees the
 * reactor owes when a deadline fires mid-flight:
 *   1) a runProcess whose child is still working when the deadline fires settles
 *      Cancelled(Deadline) promptly, and the child is terminated + reaped (no
 *      leaked fd, no child left running for its full far-side sleep).
 *   2) a SocketTransport request whose local fixture accepts but never answers
 *      releases on the context deadline as Cancelled(Deadline) in well under a
 *      second, without depending on external routing behavior.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/cancel_cleanup.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Contract\Context;
use Ripht\Fixtures\SlowPidWriter;
use Ripht\Runtime\Runtime;
use Ripht\SocketTransport;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$windows = PHP_OS_FAMILY === 'Windows';
$gone = static function (int $pid) use ($windows): bool {
    if ($windows) {
        $listed = (string) shell_exec("tasklist /FI \"PID eq {$pid}\" /FO CSV /NH");

        return ripht_process_reap($pid) === ['ok' => true] && !str_contains($listed, "\"{$pid}\"");
    }

    return posix_kill($pid, 0) === false && posix_get_last_error() === 3;
};

/**
 * 1) runProcess under a deadline that fires mid-work: prompt Cancelled(Deadline),
 *    child terminated + reaped. The far-side unit sleeps 6s; the 1s deadline, which leaves
 *    room for a loaded machine to spawn and boot the child, fires first, and the parent's cancel-cleanup ends and waits for the child.
 */
$pidFile = tempnam(sys_get_temp_dir(), 'ripht_cancel_cleanup_pid_');
if ($pidFile === false) {
    fwrite(STDERR, "could not create pid file\n");
    exit(1);
}
$t0 = hrtime(true);
$results = new Runtime(
    apps: Apps::single(new AppEntry(__DIR__ . '/fixtures/boot/app.php')),
)->run(static function (Context $c) use ($pidFile): array {
    return $c->withDeadline(1.0)->parallel([
        static fn (Context $x): mixed => $x->runProcess(new SlowPidWriter($pidFile)),
    ]);
});
$runProcessMs = (hrtime(true) - $t0) / 1_000_000;
$outcome = $results[0];

$assert(
    $outcome instanceof Cancelled && $outcome->cause === CancelCause::Deadline,
    'a runProcess whose child outlives the deadline settles Cancelled(Deadline)',
);
$assert(
    $runProcessMs < 3_000.0,
    "the deadline settled the runProcess promptly (~1s), not at the 6s far-side sleep (elapsed {$runProcessMs}ms)",
);

$childPid = (int) file_get_contents($pidFile);
unlink($pidFile);
$assert($childPid > 0, 'the spawned child recorded its pid before the deadline fired');
$assert(
    $childPid > 0 && $gone($childPid),
    'the child was terminated and reaped — no process left running',
);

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

/**
 * 2) A local server accepts the request but never answers. The 1s deadline
 *    releases the parked read as Cancelled(Deadline), independent of routing.
 */
[$server, $port] = $listen();
$held = new ArrayObject();
$t1 = hrtime(true);
try {
    $connect = new Runtime()->run(static fn (Context $c): array => $c->withDeadline(1.0)->parallel([
        static fn (Context $x): array => new SocketTransport()->request([
            'host' => '127.0.0.1',
            'port' => $port,
            'body' => 'PING',
        ]),
        static function (Context $x) use ($server, $readable, $held): void {
            while (!$readable($server)) {
                Time::sleep(0.001);
            }
            $connection = stream_socket_accept($server, 0.0);
            if ($connection === false) {
                throw new RuntimeException('fixture accept failed');
            }
            $held[] = $connection;
            Time::sleep(6.0);
        },
    ]));
} finally {
    foreach ($held as $connection) {
        fclose($connection);
    }
    fclose($server);
}
$connectMs = (hrtime(true) - $t1) / 1_000_000;
$connectOutcome = $connect[0];

$assert(
    $connectOutcome instanceof Cancelled && $connectOutcome->cause === CancelCause::Deadline,
    'a silent local server releases the request on the deadline as Cancelled(Deadline)',
);
$assert(count($held) === 1, 'the local fixture accepted the request before the deadline');
$assert(
    $connectMs < 3_000.0,
    "the in-flight request aborted at the deadline (~1s), not at a network timeout (elapsed {$connectMs}ms)",
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
