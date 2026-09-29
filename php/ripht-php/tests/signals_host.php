<?php

declare(strict_types=1);

/**
 * The `signals` endpoint on the real host (`bin/ripht run`), with no signal sent:
 *   1) the_host_registers_the_signals_endpoint — `tryOpen('signals')` returns a handle
 *   2) a_quiet_watch_lets_run_return — `Runtime::run` watches for signals while it runs,
 *      returns its main value, and ends the watch on its way out
 *   3) main_starts_on_the_acknowledgement — `$main` starts < 50 ms after `run()` is entered,
 *      subscribed: the host's `subscribed` frame ends the wait, not its 250 ms bound
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/signals_host.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Native\Duplex as NativeDuplex;
use Ripht\Native\Reactor;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$case = 'the_host_registers_the_signals_endpoint';
try {
    $handle = new NativeDuplex()->tryOpen('signals');
    $assert(is_int($handle), "{$case}: tryOpen('signals') returns a handle (got " . get_debug_type($handle) . ')');
    if (is_int($handle)) {
        new Reactor()->close($handle);
    }
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'a_quiet_watch_lets_run_return';
try {
    $watching = null;
    $inside = null;
    $t0 = hrtime(true);
    $result = new Runtime()->run(static function () use (&$watching, &$inside): string {
        Time::sleep(0.05);
        $inside = Scheduler::current();
        $watching = $inside->isWatchingSignals();

        return 'ran';
    });
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($watching === true, "{$case}: the Runtime watched the signals endpoint while it ran");
    $assert($result === 'ran', "{$case}: run() returned the main value");
    $assert($elapsedMs < 1_000.0, "{$case}: the watch never held the loop open (elapsed {$elapsedMs} ms)");
    $assert($inside instanceof Scheduler && !$inside->isWatchingSignals(), "{$case}: run() ended the watch on its way out");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'main_starts_on_the_acknowledgement';
try {
    $startedNs = null;
    $watching = null;
    $t0 = hrtime(true);
    new Runtime()->run(static function () use (&$startedNs, &$watching): void {
        $startedNs = hrtime(true);
        $watching = Scheduler::current()->isWatchingSignals();
    });
    $entryMs = $startedNs === null ? null : ($startedNs - $t0) / 1_000_000;
    $assert($watching === true, "{$case}: \$main ran subscribed");
    $assert($entryMs !== null && $entryMs < 50.0, "{$case}: \$main started on the ack (entry " . var_export($entryMs, true) . ' ms)');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
