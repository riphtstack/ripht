<?php

declare(strict_types=1);

/**
 * Fiber-local storage cost, per operation, measured inside a scheduled fiber under the
 * deterministic and the real runtime. Each figure is the best of three runs of N
 * operations with the cost of an empty loop of the same shape subtracted; `bound` and
 * `unbound` also subtract calling their body, so they are what entering and leaving an
 * extent costs. `spawn_delta_ns` is what a populated fiber-local record adds to spawning
 * and running one fiber, against an empty record.
 *
 * Gates: `current()` with an instance bound (`current_hit`) and with none bound
 * (`current_miss`) stay under 200 ns, and the two runtimes agree within 25% on both. The
 * agreement holds only on a machine that is not saturated: under CPU contention the real
 * runtime's reads run consistently slower than the deterministic one's, while an empty
 * loop stays equal in both. So when the one-minute load reaches 0.75 per logical CPU the
 * agreement is reported skipped; the 200 ns gates always apply.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/fiber_local_bench.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Fixtures\Local\RequestId;
use Ripht\Fixtures\Local\Tracker;
use Ripht\Fixtures\Local\Trail;
use Ripht\Fixtures\Local\User;
use Ripht\Runtime\Runtime;

const N = 1_000_000;
const REPS = 3;
const SPAWNS = 10_000;
const GATE_NS = 200.0;
const MODE_TOLERANCE = 0.25;
const SATURATED_LOAD_PER_CPU = 0.75;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** Nanoseconds per iteration of `$loop(N)`. */
$time = static function (\Closure $loop, int $n): float {
    $started = hrtime(true);
    $loop($n);

    return (hrtime(true) - $started) / $n;
};

/**
 * One pass of every measurement in a fresh run; raw per-iteration figures, before the
 * baseline is subtracted.
 *
 * @return array<string, float>
 */
$pass = static function (Runtime $runtime) use ($time): array {
    $noop = static fn (): null => null;
    $raw = [];

    $runtime->run(static function (Context $c) use ($time, $noop, &$raw): void {
        $raw['baseline'] = $time(static function (int $n): void {
            for ($i = 0; $i < $n; $i++) {
                $v = $i;
            }
        }, N);
        $raw['baseline_call'] = $time(static function (int $n) use ($noop): void {
            for ($i = 0; $i < $n; $i++) {
                $v = $noop();
            }
        }, N);
        new RequestId('bench')->bound(static function () use ($time, &$raw): void {
            $raw['current_hit'] = $time(static function (int $n): void {
                for ($i = 0; $i < $n; $i++) {
                    $v = RequestId::current();
                }
            }, N);
        });
        new Tracker()->bound(static function () use ($time, &$raw): void {
            $raw['unshared_current_hit'] = $time(static function (int $n): void {
                for ($i = 0; $i < $n; $i++) {
                    $v = Tracker::current();
                }
            }, N);
        });
        $raw['current_miss'] = $time(static function (int $n): void {
            for ($i = 0; $i < $n; $i++) {
                $v = RequestId::current();
            }
        }, N);
        $id = new RequestId('bench');
        $raw['bound'] = $time(static function (int $n) use ($id, $noop): void {
            for ($i = 0; $i < $n; $i++) {
                $v = $id->bound($noop);
            }
        }, N);
        $raw['unbound'] = $id->bound(static fn (): float => $time(static function (int $n) use ($noop): void {
            for ($i = 0; $i < $n; $i++) {
                $v = RequestId::unbound($noop);
            }
        }, N));

        $works = array_fill(0, SPAWNS, static fn (): null => null);
        $raw['spawn_empty'] = $time(static function (int $n) use ($c, $works): void {
            $c->parallel($works);
        }, SPAWNS);

        /** A populated record: three `Shared` classes and one `Unshared` class bound. */
        $raw['spawn_populated'] = new RequestId('bound')->bound(
            static fn (): float => new Trail()->bound(
                static fn (): float => new User('bound')->bound(
                    static fn (): float => new Tracker()->bound(
                        static fn (): float => $time(static function (int $n) use ($c, $works): void {
                            $c->parallel($works);
                        }, SPAWNS),
                    ),
                ),
            ),
        );
    });

    return $raw;
};

/**
 * Best of REPS for each mode, the modes interleaved so drift in the machine's state
 * affects both alike.
 *
 * @var array<string, array<string, float>> $best
 */
$best = ['deterministic' => [], 'real' => []];
for ($rep = 0; $rep < REPS; $rep++) {
    foreach (['deterministic' => Runtime::deterministic(), 'real' => new Runtime()] as $mode => $runtime) {
        foreach ($pass($runtime) as $metric => $ns) {
            $best[$mode][$metric] = min($best[$mode][$metric] ?? INF, $ns);
        }
    }
}

$report = [];
foreach ($best as $mode => $raw) {
    $net = static fn (float $ns, float $base): float => round(max(0.0, $ns - $base), 1);
    $report[$mode] = [
        'current_hit_ns' => $net($raw['current_hit'], $raw['baseline']),
        'current_miss_ns' => $net($raw['current_miss'], $raw['baseline']),
        'unshared_current_hit_ns' => $net($raw['unshared_current_hit'], $raw['baseline']),
        'bound_ns' => $net($raw['bound'], $raw['baseline_call']),
        'unbound_ns' => $net($raw['unbound'], $raw['baseline_call']),
        'spawn_ns' => round($raw['spawn_empty'], 1),
        'spawn_delta_ns' => round($raw['spawn_populated'] - $raw['spawn_empty'], 1),
    ];
}

foreach ($report as $mode => $figures) {
    $assert($figures['current_hit_ns'] < GATE_NS, "{$mode}: current_hit_ns {$figures['current_hit_ns']} < " . GATE_NS);
    $assert($figures['current_miss_ns'] < GATE_NS, "{$mode}: current_miss_ns {$figures['current_miss_ns']} < " . GATE_NS);
}
/**
 * The one-minute load per logical CPU, or null where the platform reports either one not at
 * all (`sys_getloadavg` is absent on Windows).
 */
$loadPerCpu = (static function (): ?float {
    $load = function_exists('sys_getloadavg') ? sys_getloadavg() : false;
    if ($load === false) {
        return null;
    }
    $cpus = match (PHP_OS_FAMILY) {
        'Darwin' => (int) shell_exec('sysctl -n hw.logicalcpu'),
        'Linux' => (int) shell_exec('nproc'),
        default => 0,
    };

    return $cpus > 0 ? $load[0] / $cpus : null;
})();

$skipped = [];
if ($loadPerCpu !== null && $loadPerCpu >= SATURATED_LOAD_PER_CPU) {
    $skipped[] = sprintf('mode agreement: the machine is saturated (load %.2f per CPU)', $loadPerCpu);
} else {
    foreach (['current_hit_ns', 'current_miss_ns'] as $metric) {
        $a = $report['deterministic'][$metric];
        $b = $report['real'][$metric];
        $spread = min($a, $b) > 0.0 ? max($a, $b) / min($a, $b) - 1.0 : 0.0;
        $assert($spread <= MODE_TOLERANCE, sprintf('%s: deterministic %.1f vs real %.1f within 25%%', $metric, $a, $b));
    }
}

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
    'skipped' => $skipped,
    'n' => N,
    'reps' => REPS,
    'php' => PHP_VERSION,
    'report' => $report,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
