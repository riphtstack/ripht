<?php

declare(strict_types=1);

/**
 * Named Rust offload jobs: `Ripht\Offload::call($job, $input)` runs a job the host
 * registered on the floor's thread pool and parks the calling fiber until the reply. The
 * test host registers `reverse`, `fail`, `panic`, `sleep <ms>`, and `size <n>`.
 *
 * - a reply round-trips, byte for byte, with NUL bytes and past 1 MiB each way;
 * - a job's error settles `Threw(Ripht\Offload\JobFailed)` naming the job, a panic
 *   `HostFault('offload: job_panicked')`, an unknown name `HostFault`;
 * - a job runs off the carrier: a ticker keeps ticking while `sleep` runs;
 * - a deadline cancels a running call promptly and the next call still answers;
 * - eight `sleep 100` calls in parallel overlap: they finish in well under eight times one call.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   tests/bin/test-host tests/offload.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Offload;
use Ripht\Offload\JobFailed;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\Completed;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Threw;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};
$results = [];

$summarize = static fn (mixed $outcome): string => match (true) {
    $outcome instanceof Completed => 'Completed',
    $outcome instanceof Threw => "Threw {$outcome->class}: {$outcome->message}",
    $outcome instanceof HostFault => "HostFault: {$outcome->reason}",
    $outcome instanceof Cancelled => "Cancelled: {$outcome->cause->name}",
    default => get_debug_type($outcome),
};

/** Runs `$work` as the only unit of one runtime and returns its completion. */
$settle = static fn (\Closure $work): mixed => new Runtime()->run(
    static fn (Context $c): array => $c->parallel([$work]),
)[0];

$milliseconds = static fn (int $startedNs): float => round((hrtime(true) - $startedNs) / 1_000_000, 1);

/* ---- round trip, binary-safe, past 1 MiB ------------------------------------------- */
$allBytes = implode('', array_map(chr(...), range(0, 255)));
$large = str_repeat($allBytes, (3 << 20) / 256);
$tripOutcome = $settle(static fn (): array => [
    'reverse' => Offload::call('reverse', 'offload'),
    'binary' => Offload::call('reverse', $allBytes),
    'large' => Offload::call('reverse', $large),
    'sized' => Offload::call('size', (string) ((2 << 20) + 7)),
    'empty' => Offload::call('reverse', ''),
]);
$trip = $tripOutcome instanceof Completed && is_array($tripOutcome->value) ? $tripOutcome->value : null;
$assert($trip !== null, "the round-trip unit completed (got {$summarize($tripOutcome)})");
if ($trip !== null) {
    $assert($trip['reverse'] === 'daolffo', 'reverse answers the reversed input');
    $assert($trip['binary'] === strrev($allBytes), 'all 256 byte values, NUL included, round-trip');
    $assert($trip['large'] === strrev($large), 'a 3 MiB input and reply round-trip byte for byte');
    $sizedLength = strlen($trip['sized']);
    $assert($sizedLength === (2 << 20) + 7, "size answers exactly 2 MiB + 7 bytes (got {$sizedLength})");
    $assert(
        $sizedLength > 300 && ord($trip['sized'][0]) === 0 && ord($trip['sized'][300]) === 300 % 251,
        'the sized reply carries its i % 251 pattern',
    );
    $assert($trip['empty'] === '', 'an empty input answers an empty reply');
}

/* ---- a job error, a panic, an unknown job ------------------------------------------ */
$failed = $settle(static fn (): string => Offload::call('fail', 'bad input'));
$results['fail'] = $summarize($failed);
$assert(
    $failed instanceof Threw && $failed->class === JobFailed::class,
    "a failing job settles Threw(JobFailed) (got {$summarize($failed)})",
);
$assert(
    $failed instanceof Threw && str_contains($failed->message, 'fail') && str_contains($failed->message, 'bad input'),
    'the JobFailed message names the job and carries its error',
);

$panicked = $settle(static fn (): string => Offload::call('panic', ''));
$results['panic'] = $summarize($panicked);
$assert(
    $panicked instanceof HostFault && $panicked->reason === 'offload: job_panicked',
    "a panicking job settles HostFault(offload: job_panicked) (got {$summarize($panicked)})",
);

$unknown = $settle(static fn (): string => Offload::call('no-such-job', ''));
$results['unknown'] = $summarize($unknown);
$assert(
    $unknown instanceof HostFault && str_contains($unknown->reason, 'unknown_job'),
    "an unregistered job settles HostFault(unknown_job) (got {$summarize($unknown)})",
);

/* ---- off the carrier: a ticker keeps ticking while `sleep 300` runs ---------------- */
$ticks = 0;
$sleepDone = false;
new Runtime()->run(static function (Context $c) use (&$ticks, &$sleepDone): void {
    $c->parallel([
        static function () use (&$sleepDone): void {
            Offload::call('sleep', '300');
            $sleepDone = true;
        },
        static function () use (&$ticks, &$sleepDone): void {
            while (!$sleepDone) {
                Time::sleep(0.02);
                $ticks++;
            }
        },
    ]);
});
$results['ticksDuringSleep300'] = $ticks;
$assert($ticks >= 5, "a ticker kept ticking while the job slept (ticks: {$ticks})");

/* ---- a deadline cancels a running call; the next call still answers ---------------- */
$started = hrtime(true);
$deadlined = new Runtime()->run(
    static fn (Context $c): array => $c->withDeadline(0.05)->parallel([
        static fn (): string => Offload::call('sleep', '500'),
    ]),
)[0];
$deadlineMs = $milliseconds($started);
$results['deadlineMs'] = $deadlineMs;
$assert(
    $deadlined instanceof Cancelled && $deadlined->cause === CancelCause::Deadline,
    "withDeadline(0.05) around sleep 500 settles Cancelled(Deadline) (got {$summarize($deadlined)})",
);
$assert($deadlineMs < 300.0, "the cancelled call released in under 300 ms (elapsed {$deadlineMs} ms)");

$after = $settle(static fn (): string => Offload::call('reverse', 'next'));
$assert(
    $after instanceof Completed && $after->value === 'txen',
    "the call after a cancelled one answers (got {$summarize($after)})",
);

/* ---- eight calls run at once ------------------------------------------------------- */
/**
 * The bound is relative to one measured call, because the pool has one worker per available
 * core and a timer may round a 100 ms sleep up: with two or more workers eight calls take at
 * most about four calls' time, while run one after another they take eight.
 */
$started = hrtime(true);
new Runtime()->run(static fn (): string => Offload::call('sleep', '100'));
$singleMs = $milliseconds($started);
$results['singleSleep100Ms'] = $singleMs;
$started = hrtime(true);
$eight = new Runtime()->run(
    static fn (Context $c): array => $c->parallel(array_fill(
        0,
        8,
        static fn (): string => Offload::call('sleep', '100'),
    )),
);
$parallelMs = $milliseconds($started);
$results['parallelEightSleep100Ms'] = $parallelMs;
$assert(
    array_all($eight, static fn (mixed $outcome): bool => $outcome instanceof Completed && $outcome->value === '100'),
    'all eight sleep calls completed with their input',
);
$assert(
    $parallelMs < 6 * $singleMs,
    "eight sleep 100 calls overlapped: {$parallelMs} ms is under six times one call ({$singleMs} ms)",
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures, 'results' => $results], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
