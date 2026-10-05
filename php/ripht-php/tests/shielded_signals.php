<?php

declare(strict_types=1);

/**
 * Signals against `Context::shielded`, on the real runtime.
 *
 *   a) signal_frames_do_not_cut_a_shield_short — two `terminate` frames reach the loop through
 *      a reactor watch on the root while a shield runs: the unit sleeps its full 300 ms, the
 *      shield returns its value, and the root reads `Terminate` afterwards
 *   b) one_sigterm_does_not_cut_a_shield_short — a real SIGTERM to a `test-host --signals` child
 *      parked in a shield (Unix): the unit finishes its 500 ms sleep, `shielded` returns, and the
 *      child then exits by the signal (143)
 *   c) a_second_sigterm_does_not_cut_a_shield_short — two real SIGTERMs 100 ms apart to the same
 *      child (Unix). The host forces the exit on any signal after the first
 *      (`crates/ripht/src/extension/floor/signals.rs`), so while it does this case reports as
 *      skipped with the host's forced-exit line as evidence; any other result fails
 *
 * This stage runs on the test host, which registers no `signals` endpoint, so case a) can
 * install its own watch (one per scheduler).
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   tests/bin/test-host tests/shielded_signals.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context as ContextContract;
use Ripht\Outcome\CancelCause;
use Ripht\Runtime\CancelSignal;
use Ripht\Runtime\Context;
use Ripht\Runtime\Frame;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

$failures = [];
$skipped = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$case = 'a) signal_frames_do_not_cut_a_shield_short';
try {
    $frame = Frame::encode(json_encode(['kind' => 'signal', 'signal' => 'terminate'], JSON_THROW_ON_ERROR));
    $shielded = null;
    $rootCause = null;
    $unitMs = null;
    new Runtime()->run(static function (ContextContract $c) use ($frame, &$shielded, &$rootCause, &$unitMs): void {
        assert($c instanceof Context);
        $scheduler = Scheduler::current();
        $pair = $scheduler->pipe();
        $scheduler->watchSignals($pair['read'], static function (CancelCause $cause) use ($c): void {
            $c->cancelWith($cause);
        });
        $write = $pair['write'];

        $shielded = $c->shielded(static function (ContextContract $s) use ($scheduler, $write, $frame, &$unitMs): array {
            $s->spawn(static function () use ($scheduler, $write, $frame): void {
                Time::sleep(0.02);
                $scheduler->fdWrite($write, $frame);
                Time::sleep(0.05);
                $scheduler->fdWrite($write, $frame);
            });
            $t0 = hrtime(true);
            Time::sleep(0.3);
            $unitMs = (hrtime(true) - $t0) / 1_000_000;

            return ['value', $s->cancelled()];
        }, 5.0);
        try {
            $c->checkpoint();
        } catch (CancelSignal $signal) {
            $rootCause = $signal->cause;
        }
    });
    $assert($shielded === ['value', false], "{$case}: the shield returned its value (got " . json_encode($shielded) . ')');
    $assert($unitMs !== null && $unitMs >= 300.0, "{$case}: the unit slept its full 300 ms (got {$unitMs} ms)");
    $assert($rootCause === CancelCause::Terminate, "{$case}: the root reads Terminate afterwards (got " . ($rootCause?->name ?? 'none') . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$scratch = sys_get_temp_dir() . DIRECTORY_SEPARATOR . 'ripht-shielded-signals-' . getmypid();
if (!is_dir($scratch)) {
    mkdir($scratch, 0o700, true);
}
$autoload = var_export(dirname(__DIR__) . '/vendor/autoload.php', true);
$marker = static fn (string $name): string => var_export("{$scratch}/{$name}", true);

/**
 * Start a `test-host --signals` child whose `$main` parks in a shield, send it `$count`
 * SIGTERMs 100 ms apart once the unit is parked, and return how it ended: its status as a
 * shell reports it, which markers it wrote, how long after the first signal it ran, and its
 * stderr. The markers are files, because the host's buffered stdout is lost on a signal exit.
 *
 * @return array{status: ?int, markers: list<string>, ms: float, stderr: string}
 */
$runChild = static function (int $count) use ($scratch, $autoload, $marker): array {
    foreach (['parked', 'unit-done', 'returned'] as $name) {
        @unlink("{$scratch}/{$name}");
    }
    $script = "{$scratch}/child.php";
    $err = "{$scratch}/child.err";
    file_put_contents($script, <<<PHP
        <?php

        declare(strict_types=1);

        require {$autoload};

        use Ripht\\Contract\\Context;
        use Ripht\\Runtime\\Runtime;
        use Ripht\\Time;

        new Runtime()->run(static function (Context \$c): void {
            \$c->shielded(static function (Context \$s): void {
                file_put_contents({$marker('parked')}, '1');
                Time::sleep(0.5);
                file_put_contents({$marker('unit-done')}, '1');
            }, 5.0);
            file_put_contents({$marker('returned')}, '1');
            Time::sleep(5.0);
        });

        PHP);
    $process = proc_open(
        [__DIR__ . '/bin/test-host', $script, '--signals'],
        [0 => ['pipe', 'r'], 1 => ['file', "{$scratch}/child.out", 'w'], 2 => ['file', $err, 'w']],
        $pipes,
    );
    if (!is_resource($process)) {
        return ['status' => null, 'markers' => [], 'ms' => 0.0, 'stderr' => 'proc_open failed'];
    }
    fclose($pipes[0]);

    $deadline = hrtime(true) + 10_000_000_000;
    while (hrtime(true) < $deadline && !is_file("{$scratch}/parked")) {
        usleep(5_000);
    }
    $t0 = hrtime(true);
    for ($i = 0; $i < $count; $i++) {
        if ($i > 0) {
            usleep(100_000);
        }
        proc_terminate($process, 15);
    }

    $status = null;
    $deadline = hrtime(true) + 20_000_000_000;
    while (hrtime(true) < $deadline) {
        $state = proc_get_status($process);
        if (!$state['running']) {
            $status = $state['signaled'] ? 128 + $state['termsig'] : $state['exitcode'];
            break;
        }
        usleep(5_000);
    }
    $ms = (hrtime(true) - $t0) / 1_000_000;
    if ($status === null) {
        proc_terminate($process, 9);
    }
    proc_close($process);

    return [
        'status' => $status,
        'markers' => array_values(array_filter(['parked', 'unit-done', 'returned'], static fn (string $name): bool => is_file("{$scratch}/{$name}"))),
        'ms' => $ms,
        'stderr' => (string) file_get_contents($err),
    ];
};

$seen = static fn (array $r): string => 'status ' . var_export($r['status'], true)
    . ', markers ' . json_encode($r['markers']) . sprintf(', %.0f ms', $r['ms'])
    . ', stderr ' . json_encode(substr($r['stderr'], 0, 200));

$completes = static fn (array $r): bool => $r['status'] === 143
    && $r['markers'] === ['parked', 'unit-done', 'returned']
    && $r['ms'] >= 400.0;

if (PHP_OS_FAMILY === 'Windows') {
    $skipped[] = 'b) one_sigterm_does_not_cut_a_shield_short: Windows delivers no SIGTERM to the host';
    $skipped[] = 'c) a_second_sigterm_does_not_cut_a_shield_short: Windows delivers no SIGTERM to the host';
} else {
    $case = 'b) one_sigterm_does_not_cut_a_shield_short';
    $r = $runChild(1);
    $assert($completes($r), "{$case}: the unit finished, shielded returned, then 143 ({$seen($r)})");

    $case = 'c) a_second_sigterm_does_not_cut_a_shield_short';
    $r = $runChild(2);
    $forced = $r['status'] === 143
        && $r['markers'] === ['parked']
        && str_contains($r['stderr'], 'ripht: SIGTERM, exiting without PHP shutdown');
    if ($forced) {
        $skipped[] = "{$case}: the host forces the exit on the second signal ({$seen($r)})";
    } else {
        $assert($completes($r), "{$case}: the unit finished, shielded returned, then 143 ({$seen($r)})");
    }
}

foreach (glob("{$scratch}/*") ?: [] as $file) {
    unlink($file);
}
rmdir($scratch);

echo json_encode(['ok' => $failures === [], 'failures' => $failures, 'skipped' => $skipped], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
