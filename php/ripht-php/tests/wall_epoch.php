<?php

declare(strict_types=1);

/**
 * The deterministic runtime's virtual wall epoch: `Runtime::deterministic(wallFromNs: N)` starts
 * the virtual wall clock at N nanoseconds, and `Scheduler::wallNs()` reads `now() + N`. It
 * advances only with virtual time, a runtime without an epoch reads `now()`, a real scheduler
 * refuses it with `ClockRefused`, a negative epoch is refused at construction, a reading that would
 * exceed `PHP_INT_MAX` is refused instead of overflowing, and an in-process
 * deterministic crossing runs on the same scheduler and so reads the same clock.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/wall_epoch.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Contract\Context;
use Ripht\Fixtures\ReportsWall;
use Ripht\Outcome\Completed;
use Ripht\Runtime\ClockRefused;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

/** A PHP warning or notice raised by any case is a failure: the test host only prints it. */
$raised = [];
set_error_handler(static function (int $level, string $message, string $file, int $line) use (&$raised): bool {
    $raised[] = "{$message} ({$file}:{$line})";

    return true;
});

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$epoch = 5_000_000_000;

/** 1) The epoch offsets the virtual clock, and the clock moves only with virtual time. */
$readings = Runtime::deterministic(wallFromNs: $epoch)->run(static function (Context $c): array {
    $scheduler = Scheduler::current();
    $start = $scheduler->wallNs();
    Time::sleep(1.0);
    $afterOneSecond = $scheduler->wallNs();
    $c->parallel([static function () { Time::sleep(0.5); }, static function () { Time::sleep(0.25); }]);

    return [
        'start' => $start,
        'after_sleep' => $afterOneSecond,
        'after_parallel' => $scheduler->wallNs(),
        'now_plus_epoch' => $scheduler->now() + 5_000_000_000,
    ];
});
$assert($readings['start'] === $epoch, 'the wall clock starts at the epoch');
$assert($readings['after_sleep'] === $epoch + 1_000_000_000, 'a one second virtual sleep moves the wall one second');
$assert($readings['after_parallel'] === $epoch + 1_500_000_000, 'concurrent sleeps move the wall by the longest');
$assert($readings['after_parallel'] === $readings['now_plus_epoch'], 'wallNs is now() plus the epoch');

/** 2) No epoch reads the virtual monotonic clock itself. */
$plain = Runtime::deterministic()->run(static function (): array {
    $scheduler = Scheduler::current();
    Time::sleep(2.0);

    return [$scheduler->wallNs(), $scheduler->now()];
});
$assert($plain === [2_000_000_000, 2_000_000_000], 'without an epoch wallNs equals now');

/** The default epoch is 0: no argument, the held limit alone, and the constructor all start the wall at 0. */
$defaults = [
    'deterministic()' => Runtime::deterministic()->run(static fn (): int => Scheduler::current()->wallNs()),
    'deterministic(5.0)' => Runtime::deterministic(5.0)->run(static fn (): int => Scheduler::current()->wallNs()),
    'new Runtime(deterministic: true)' => new Runtime(deterministic: true)->run(static fn (): int => Scheduler::current()->wallNs()),
];
foreach ($defaults as $how => $at) {
    $assert($at === 0, "the default epoch is 0 for {$how}");
}

/** 3) The held-clock limit and the epoch are independent settings. */
$both = Runtime::deterministic(2.5, 7)->run(static fn (): int => Scheduler::current()->wallNs());
$assert($both === 7, 'the second positional parameter is the epoch');

/** 4) A real scheduler refuses the reading. */
$refused = new Runtime()->run(static function (): string {
    try {
        Scheduler::current()->wallNs();

        return 'returned';
    } catch (ClockRefused $e) {
        return $e->getMessage();
    }
});
$assert(is_string($refused) && str_contains($refused, 'real'), 'a real scheduler refuses wallNs with ClockRefused');

/** 5) A negative epoch is refused when the runtime is built, never when it first reads. */
foreach ([-1, PHP_INT_MIN] as $bad) {
    try {
        Runtime::deterministic(wallFromNs: $bad);
        $assert(false, "a negative epoch ({$bad}) is refused");
    } catch (ClockRefused) {
        $assert(true, 'refused');
    }
}
try {
    new Runtime(deterministic: true, wallFromNs: -1);
    $assert(false, 'the constructor refuses a negative epoch');
} catch (ClockRefused) {
}

/** 6) An in-process deterministic crossing reads the caller's wall: same scheduler, same epoch. */
$apps = new Apps(main: new AppEntry(__DIR__ . '/fixtures/boot/wall.php'));
$crossed = new Runtime(deterministic: true, apps: $apps, wallFromNs: $epoch)->run(static function (Context $c): array {
    Time::sleep(0.75);
    $before = Scheduler::current()->wallNs();
    $child = $c->runProcess(new ReportsWall());
    $after = Scheduler::current()->wallNs();

    return [$before, $child instanceof Completed ? $child->value : $child::class, $after];
});
$assert($crossed === [$epoch + 750_000_000, $epoch + 750_000_000, $epoch + 750_000_000], 'a crossing reads the same epoch and the same instant');

/** 7) The reading is refused, never promoted to a float, when it would exceed PHP_INT_MAX. */
$reading = static function (int $epoch, int $virtualNs): int|string {
    $scheduler = new Scheduler(true, wallFromNs: $epoch);
    new \ReflectionProperty(Scheduler::class, 'virtualNs')->setValue($scheduler, $virtualNs);
    try {
        return $scheduler->wallNs();
    } catch (ClockRefused $e) {
        return 'refused';
    }
};
$assert($reading(PHP_INT_MAX, 0) === PHP_INT_MAX, 'an epoch of PHP_INT_MAX is read at now() == 0');
$assert($reading(5, PHP_INT_MAX - 5) === PHP_INT_MAX, 'now() == PHP_INT_MAX - epoch is accepted');
$assert($reading(5, PHP_INT_MAX - 4) === 'refused', 'one nanosecond more is refused');
$assert($reading(PHP_INT_MAX, 1) === 'refused', 'an epoch of PHP_INT_MAX is refused once now() is 1');
$assert($reading(0, PHP_INT_MAX) === PHP_INT_MAX, 'no epoch accepts now() == PHP_INT_MAX');
$assert($reading(1, PHP_INT_MAX) === 'refused', 'an epoch of 1 refuses now() == PHP_INT_MAX');

restore_error_handler();
$assert($raised === [], 'no warning or notice was raised: ' . implode('; ', $raised));

echo json_encode(['ok' => $failures === [], 'failures' => $failures, 'readings' => $readings, 'crossed' => $crossed], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
