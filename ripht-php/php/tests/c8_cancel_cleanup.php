<?php

declare(strict_types=1);

/**
 * C8 — cancel-cleanup + deadline-cancellable connect (S2 "Fixed Findings"). Two
 * resiliency guarantees the reactor owes when a deadline fires mid-flight:
 *   I1) a runProcess whose child is still working when the deadline fires settles
 *       Cancelled(Deadline) promptly, and the child is SIGKILLed + reaped (no
 *       leaked fd, no zombie, no child left running for its full far-side sleep).
 *   I4) a Net::connect / SocketTransport::request to a BLACK-HOLE address whose
 *       connect never completes releases on the context deadline as
 *       Cancelled(Deadline) in well under a second — the connect is parked on
 *       writability and is cancel-aware.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c8_cancel_cleanup -- --test-threads=1
 *   ./target/debug/run_php php/tests/c8_cancel_cleanup.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Cancelled;
use Ripht\Contract\CancelCause;
use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Registry;
use Ripht\Runtime\Runtime;
use Ripht\SocketTransport;
use Ripht\Time;

/**
 * Records its own pid to a file the parent can read, then sleeps far longer than
 * the parent's deadline. The parent's deadline must fire first, kill this child,
 * and reap it — so this far-side sleep never runs to completion.
 */
final readonly class SlowPidWriter implements Runnable
{
    public function __construct(
        public string $pidFile,
    ) {}

    public function __invoke(Context $context): int
    {
        file_put_contents($this->pidFile, (string) (getmypid() ?: 0));
        Time::sleep(3.0);

        return 1;
    }
}

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * I1) runProcess under a deadline that fires mid-work: prompt Cancelled(Deadline),
 *     child killed + reaped. The far-side unit sleeps 3s; the 150ms deadline fires
 *     first, and the parent's cancel-cleanup SIGKILLs and waits the child.
 */
$pidFile = tempnam(sys_get_temp_dir(), 'ripht_c8_pid_');
if ($pidFile === false) {
    fwrite(STDERR, "could not create pid file\n");
    exit(1);
}
$t0 = hrtime(true);
$results = new Runtime()->run(static function (Context $c) use ($pidFile): array {
    $registry = new Registry();
    $registry->declare(SlowPidWriter::class);
    $c->provide($registry);

    return $c->withDeadline(0.15)->parallel([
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
    $runProcessMs < 1_500.0,
    "the deadline settled the runProcess promptly (~150ms), not at the 3s far-side sleep (elapsed {$runProcessMs}ms)",
);

$childPid = (int) file_get_contents($pidFile);
unlink($pidFile);
$assert($childPid > 0, 'the forked child recorded its pid before the deadline fired');
$assert(
    $childPid > 0 && posix_kill($childPid, 0) === false,
    'the child was SIGKILLed and reaped — no zombie, no process left running',
);

/**
 * I4) A connect to a non-routable black-hole address never completes; the 30ms
 *     deadline releases the writable park as Cancelled(Deadline), well under a
 *     second (not the multi-second TCP connect timeout).
 */
$t1 = hrtime(true);
$connect = new Runtime()->run(static fn (Context $c): array => $c->withDeadline(0.03)->parallel([
    static fn (Context $x): array => new SocketTransport()->request([
        'host' => '10.255.255.1',
        'port' => 80,
        'body' => 'PING',
    ]),
]));
$connectMs = (hrtime(true) - $t1) / 1_000_000;
$connectOutcome = $connect[0];

$assert(
    $connectOutcome instanceof Cancelled && $connectOutcome->cause === CancelCause::Deadline,
    'a black-hole connect releases on the deadline as Cancelled(Deadline)',
);
$assert(
    $connectMs < 900.0,
    "the in-flight connect aborted at the deadline (~30ms), not at the TCP timeout (elapsed {$connectMs}ms)",
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
