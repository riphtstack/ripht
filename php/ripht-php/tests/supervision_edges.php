<?php

declare(strict_types=1);

/**
 * Supervision at the two edges of the tree: the root fiber `Runtime::run` drives, and the
 * per-work frames of `Context::parallelProcess`.
 *
 *   - `Runtime::run`: an `Unwind($v)` from `$main` returns `$v` once every child has been
 *     awaited; any other throw cancels the tree, awaits it, reaps it, and is rethrown.
 *   - `parallelProcess`: every work runs in its own framed child, so a caller's deadline
 *     cancels it (the spawned child is killed and reaped) and a parent-side defect settles
 *     its slot. Each slot is the raw `runProcess` return on success, or the frame's own
 *     completion otherwise; only a parent-side defect cancels the siblings.
 *
 * Virtual time drives every case except the deadline one, where the real fork is the point.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/supervision_edges.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\Boom;
use Ripht\Fixtures\CarriesObject;
use Ripht\Fixtures\SlowAdder;
use Ripht\Fixtures\SlowPidWriter;
use Ripht\Fixtures\Unlisted;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Completed;
use Ripht\Outcome\Refused;
use Ripht\Outcome\Threw;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;
use Ripht\Unwind;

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

$crossing = static fn (bool $deterministic): Runtime => new Runtime(
    deterministic: $deterministic,
    apps: Apps::single(new AppEntry(__DIR__ . '/fixtures/boot/app.php')),
);

/** 1) `Unwind($v)` from `$main` is its return value. */
$unwound = Runtime::deterministic()->run(static fn (Context $c): never => throw new Unwind(7));
$assert($unwound === 7, 'unwind_from_main_returns_its_value: run() returned ' . var_export($unwound, true));

/** 2) Any other throw escapes `run()`, after the root scope has been reaped. */
$log = [];
$escaped = null;
try {
    Runtime::deterministic()->run(static function (Context $c) use (&$log): never {
        $c->onReap(static function () use (&$log): void {
            $log[] = 'root-reaped';
        });
        throw new \RuntimeException('main failed');
    });
} catch (\RuntimeException $error) {
    $escaped = $error;
    $log[] = 'caught';
}
$assert(
    $escaped !== null && $escaped->getMessage() === 'main failed',
    'throw_from_main_propagates_after_reap: the RuntimeException escapes run()',
);
$assert(
    $log === ['root-reaped', 'caught'],
    'throw_from_main_propagates_after_reap: the root onReap ran before the caller caught (' . implode(',', $log) . ')',
);

/** 3) An `Unwind` awaits a running child rather than cancelling it. */
$finished = false;
$awaited = Runtime::deterministic()->run(static function (Context $c) use (&$finished): never {
    $c->spawn(static function (Context $x) use (&$finished): void {
        Time::sleep(0.2);
        $finished = true;
    });
    throw new Unwind(1);
});
$assert($awaited === 1, 'unwind_awaits_a_running_child: run() returned the Unwind value');
$assert($finished, 'unwind_awaits_a_running_child: the child ran to completion');

/**
 * 4) A throw from `$main` cancels a long child instead of waiting it out. `$main` yields
 *    once so the child starts and parks in its 30 s sleep; the child's `onReap` then runs
 *    (with a `Cancelled` completion) before `run()` rethrows. Virtual time makes the bound
 *    exact: the child settles at 0.01 s, not at its 30 s sleep.
 */
$log = [];
$childCompletion = null;
$rethrown = false;
try {
    Runtime::deterministic()->run(static function (Context $c) use (&$log, &$childCompletion): never {
        $c->spawn(static function (Context $x) use (&$log, &$childCompletion): void {
            $x->onReap(static function (Completion $completion) use (&$log, &$childCompletion): void {
                $childCompletion = $completion;
                $log[] = 'child-reaped';
            });
            Time::sleep(30.0);
            $log[] = 'child-slept';
        });
        Time::sleep(0.01);
        throw new \RuntimeException('main failed');
    });
} catch (\RuntimeException) {
    $rethrown = true;
    $log[] = 'caught';
}
$assert($rethrown, 'throw_from_main_cancels_a_long_child: run() rethrew');
$assert(
    $log === ['child-reaped', 'caught'],
    'throw_from_main_cancels_a_long_child: the child reaped before run() rethrew, never finishing its sleep (' . implode(',', $log) . ')',
);
$assert(
    $childCompletion instanceof Cancelled && $childCompletion->durationNs < 1_000_000_000,
    'throw_from_main_cancels_a_long_child: the child settled Cancelled within 1 s',
);

/**
 * 5) A caller's deadline cancels a `parallelProcess` batch over real child processes. Each far-side
 *    unit records its pid and sleeps 6 s; the 1 s deadline settles both slots `Cancelled`. The deadline
 *    leaves room for a loaded machine to spawn and boot each child before it is cancelled.
 *    Each pid must be absent from the OS process list and accepted as already reaped by
 *    Ripht's floor. Unix additionally checks that no exited child is waiting to be reaped.
 */
$pidFiles = [];
foreach ([0, 1] as $slot) {
    $pidFile = tempnam(sys_get_temp_dir(), 'ripht_supervision_pid_');
    if ($pidFile === false) {
        fwrite(STDERR, "could not create pid file\n");
        exit(1);
    }
    $pidFiles[$slot] = $pidFile;
}
$t0 = hrtime(true);
$deadlined = $crossing(false)->run(static fn (Context $c): array => $c->withDeadline(1.0)->parallelProcess([
    new SlowPidWriter($pidFiles[0]),
    new SlowPidWriter($pidFiles[1]),
]));
$elapsedMs = (hrtime(true) - $t0) / 1_000_000;
$assert(
    is_array($deadlined) && array_all(
        $deadlined,
        static fn (mixed $r): bool => $r instanceof Cancelled && $r->cause === CancelCause::Deadline,
    ),
    'parallel_process_deadline_settles_cancelled: both slots settled Cancelled(Deadline)',
);
$assert($elapsedMs < 4_000.0, "parallel_process_deadline_settles_cancelled: bounded by the deadline (elapsed {$elapsedMs}ms)");
foreach ($pidFiles as $slot => $pidFile) {
    $pid = (int) file_get_contents($pidFile);
    unlink($pidFile);
    $assert($pid > 0, "parallel_process_deadline_settles_cancelled: child {$slot} recorded its pid");
    $assert(
        $pid > 0 && $gone($pid),
        "parallel_process_deadline_settles_cancelled: child {$slot} was killed and reaped",
    );
}
if (function_exists('pcntl_waitpid')) {
    $assert(
        pcntl_waitpid(-1, $status, WNOHANG) <= 0,
        'parallel_process_deadline_settles_cancelled: no exited child is left unreaped',
    );
}

/**
 * 6) A work that cannot be projected settles its own slot as `Threw` and the call returns;
 *    as a parent-side defect it cancels its not-yet-settled siblings.
 */
$projected = $crossing(true)->run(static fn (Context $c): array => $c->parallelProcess([
    new CarriesObject(new \stdClass()),
    new SlowAdder(1, 2),
    new SlowAdder(3, 4),
]));
$assert(is_array($projected), 'parallel_process_projection_throw_settles_its_slot: the call returned');
$assert(
    is_array($projected) && $projected[0] instanceof Threw && $projected[0]->class === \InvalidArgumentException::class,
    'parallel_process_projection_throw_settles_its_slot: the defective slot is Threw(InvalidArgumentException)',
);
$assert(
    is_array($projected) && array_all(
        array_slice($projected, 1),
        static fn (mixed $r): bool => $r instanceof Cancelled && $r->cause === CancelCause::SiblingFault,
    ),
    'parallel_process_projection_throw_settles_its_slot: the siblings settled Cancelled(SiblingFault)',
);

/** 7) A job that throws inside its own child is a result, not a slot defect: siblings run on. */
$jobs = $crossing(true)->run(static fn (Context $c): array => $c->parallelProcess([
    new Boom('job failed'),
    new SlowAdder(1, 2),
    new Adder(3, 4),
]));
$assert(
    is_array($jobs) && $jobs[0] instanceof Threw && $jobs[0]->message === 'job failed',
    'parallel_process_job_threw_does_not_cancel_siblings: the failed job is its Threw completion',
);
$assert(
    is_array($jobs) && $jobs[1] instanceof Completed && $jobs[1]->value === 3
        && $jobs[2] instanceof Completed && is_array($jobs[2]->value) && $jobs[2]->value['sum'] === 7,
    'parallel_process_job_threw_does_not_cancel_siblings: the siblings completed',
);

/**
 * 8) Every slot is `Completion|Refused`: a successful slot is the raw `runProcess`
 *    return — never a `Completed` wrapping a `Completed` — and a child-side refusal is the
 *    raw `Refused`.
 */
$flat = $crossing(true)->run(static fn (Context $c): array => $c->parallelProcess([
    new Adder(20, 22),
    new Unlisted(),
]));
$assert(
    is_array($flat) && array_is_list($flat) && array_all(
        $flat,
        static fn (mixed $r): bool => $r instanceof Completion || $r instanceof Refused,
    ),
    'parallel_process_slot_type: every slot is Completion|Refused',
);
$assert(
    is_array($flat) && $flat[0] instanceof Completed && is_array($flat[0]->value) && $flat[0]->value['sum'] === 42,
    'parallel_process_slot_type: a successful slot is the raw runProcess Completed',
);
$assert(
    is_array($flat) && $flat[1] instanceof Refused && $flat[1]->reason === 'undeclared',
    'parallel_process_slot_type: a child-side refusal is the raw Refused',
);

/**
 * 9) `maxInFlight` bounds how many works are in flight at once. Three works that each
 *    sleep 30 ms on the virtual clock take ≥ 90 ms one at a time, and 30 ms unbounded.
 */
$windowed = static fn (?int $maxInFlight): mixed => $crossing(true)->run(static function (Context $c) use ($maxInFlight): array {
    $started = Scheduler::current()->now();
    $results = $c->parallelProcess(
        [new SlowAdder(1, 2), new SlowAdder(3, 4), new SlowAdder(5, 6)],
        maxInFlight: $maxInFlight,
    );

    return ['results' => $results, 'elapsedNs' => Scheduler::current()->now() - $started];
});
$sums = static fn (mixed $run): array => is_array($run) && is_array($run['results'])
    ? array_map(static fn (mixed $r): mixed => $r instanceof Completed ? $r->value : null, $run['results'])
    : [];
$serial = $windowed(1);
$assert(
    is_array($serial) && is_int($serial['elapsedNs']) && $serial['elapsedNs'] >= 90_000_000,
    'parallel_process_max_in_flight_serializes: one at a time takes >= 90 ms (elapsed '
        . var_export(is_array($serial) ? $serial['elapsedNs'] : null, true) . 'ns)',
);
$assert($sums($serial) === [3, 7, 11], 'parallel_process_max_in_flight_serializes: every work completed in its slot');
$unbounded = $windowed(null);
$assert(
    is_array($unbounded) && is_int($unbounded['elapsedNs']) && $unbounded['elapsedNs'] < 60_000_000,
    'parallel_process_max_in_flight_serializes: unbounded runs all at once (elapsed '
        . var_export(is_array($unbounded) ? $unbounded['elapsedNs'] : null, true) . 'ns)',
);
$assert($sums($unbounded) === [3, 7, 11], 'parallel_process_max_in_flight_serializes: unbounded, every work completed in its slot');

/**
 * 10) A projection throw in the first work under `maxInFlight: 1` cancels the nursery
 *     before the rest launch: each settles `Cancelled(SiblingFault)` without running.
 */
$projectedSerial = $crossing(true)->run(static fn (Context $c): array => $c->parallelProcess(
    [new CarriesObject(new \stdClass()), new SlowAdder(1, 2), new SlowAdder(3, 4)],
    maxInFlight: 1,
));
$assert(
    is_array($projectedSerial) && $projectedSerial[0] instanceof Threw,
    'parallel_process_max_in_flight_sibling_fault: the defective slot is Threw',
);
$assert(
    is_array($projectedSerial) && count($projectedSerial) === 3 && array_all(
        array_slice($projectedSerial, 1),
        static fn (mixed $r): bool => $r instanceof Cancelled && $r->cause === CancelCause::SiblingFault && $r->durationNs === 0,
    ),
    'parallel_process_max_in_flight_sibling_fault: the unlaunched works settled Cancelled(SiblingFault) without running',
);

/**
 * 11) A caller's deadline under `maxInFlight: 1` over real child processes: the in-flight child is
 *     killed and reaped, the waiting work never spawns, and both slots settle `Cancelled`.
 */
$windowPidFiles = [];
foreach ([0, 1] as $slot) {
    $pidFile = tempnam(sys_get_temp_dir(), 'ripht_supervision_pid_');
    if ($pidFile === false) {
        fwrite(STDERR, "could not create pid file\n");
        exit(1);
    }
    $windowPidFiles[$slot] = $pidFile;
}
$t0 = hrtime(true);
$windowDeadlined = $crossing(false)->run(static fn (Context $c): array => $c->withDeadline(1.0)->parallelProcess(
    [new SlowPidWriter($windowPidFiles[0]), new SlowPidWriter($windowPidFiles[1])],
    maxInFlight: 1,
));
$elapsedMs = (hrtime(true) - $t0) / 1_000_000;
$assert(
    is_array($windowDeadlined) && count($windowDeadlined) === 2 && array_all(
        $windowDeadlined,
        static fn (mixed $r): bool => $r instanceof Cancelled && $r->cause === CancelCause::Deadline,
    ),
    'parallel_process_max_in_flight_deadline: both slots settled Cancelled(Deadline)',
);
$assert($elapsedMs < 4_000.0, "parallel_process_max_in_flight_deadline: bounded by the deadline (elapsed {$elapsedMs}ms)");
$firstPid = (int) file_get_contents($windowPidFiles[0]);
$secondPid = (string) file_get_contents($windowPidFiles[1]);
array_map(unlink(...), $windowPidFiles);
$assert(
    $firstPid > 0 && $gone($firstPid),
    'parallel_process_max_in_flight_deadline: the in-flight child was killed and reaped',
);
$assert($secondPid === '', 'parallel_process_max_in_flight_deadline: the waiting work never spawned');
if (function_exists('pcntl_waitpid')) {
    $assert(
        pcntl_waitpid(-1, $status, WNOHANG) <= 0,
        'parallel_process_max_in_flight_deadline: no exited child is left unreaped',
    );
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
