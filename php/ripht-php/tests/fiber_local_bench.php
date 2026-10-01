<?php

declare(strict_types=1);

/**
 * Fiber-local storage cost, per operation, measured inside a scheduled fiber under the
 * deterministic and the real runtime. Each figure is the best of three runs of N
 * operations with the cost of an empty loop of the same shape subtracted; `with` also
 * subtracts calling its body. `spawn_delta_ns` is what a populated fiber-local record
 * adds to spawning and running one fiber, against an empty record.
 *
 * Gates: `get` and a missing `find` stay under 200 ns, and the two runtimes agree
 * within 25% on both. The agreement holds only on a machine that is not saturated: under
 * CPU contention the real runtime's reads run consistently slower than the deterministic
 * one's, while an empty loop stays equal in both. So when the one-minute load reaches
 * 0.75 per logical CPU the agreement is reported skipped; the 200 ns gates always apply.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/fiber_local_bench.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Local\Inheritance;
use Ripht\Local\Key;
use Ripht\Local\Slot;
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
    $key = new Key(Inheritance::Inherit);
    $unbound = new Key(Inheritance::Inherit);
    $slot = new Slot(static fn (): int => 0, Inheritance::Isolate);
    $noop = static fn (): null => null;
    $raw = [];

    $runtime->run(static function (Context $c) use ($time, $key, $unbound, $slot, $noop, &$raw): void {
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
        $key->with(1, static function () use ($time, $key, &$raw): void {
            $raw['get'] = $time(static function (int $n) use ($key): void {
                for ($i = 0; $i < $n; $i++) {
                    $v = $key->get();
                }
            }, N);
            $raw['find_hit'] = $time(static function (int $n) use ($key): void {
                for ($i = 0; $i < $n; $i++) {
                    $v = $key->find();
                }
            }, N);
        });
        $raw['find_miss'] = $time(static function (int $n) use ($unbound): void {
            for ($i = 0; $i < $n; $i++) {
                $v = $unbound->find();
            }
        }, N);
        $raw['bound_miss'] = $time(static function (int $n) use ($unbound): void {
            for ($i = 0; $i < $n; $i++) {
                $v = $unbound->bound();
            }
        }, N);
        $raw['with'] = $time(static function (int $n) use ($key, $noop): void {
            for ($i = 0; $i < $n; $i++) {
                $v = $key->with($i, $noop);
            }
        }, N);
        $slot->get();
        $raw['slot_get'] = $time(static function (int $n) use ($slot): void {
            for ($i = 0; $i < $n; $i++) {
                $v = $slot->get();
            }
        }, N);
        $raw['slot_set'] = $time(static function (int $n) use ($slot): void {
            for ($i = 0; $i < $n; $i++) {
                $slot->set($i);
            }
        }, N);

        $works = array_fill(0, SPAWNS, static fn (): null => null);
        $raw['spawn_empty'] = $time(static function (int $n) use ($c, $works): void {
            $c->parallel($works);
        }, SPAWNS);

        /** A populated record: eight inherited keys bound and two inheriting slots touched. */
        $keys = array_map(static fn (int $_): Key => new Key(Inheritance::Inherit), range(1, 8));
        $shared = new Slot(static fn (): int => 0, Inheritance::Inherit);
        $copied = new Slot(static fn (): int => 0, Inheritance::Snapshot);
        $shared->get();
        $copied->get();
        $bindAll = static function (array $remaining, \Closure $body) use (&$bindAll): mixed {
            if ($remaining === []) {
                return $body();
            }
            $next = array_shift($remaining);

            return $next->with('bound', static fn (): mixed => $bindAll($remaining, $body));
        };
        $raw['spawn_populated'] = $bindAll($keys, static fn (): float => $time(static function (int $n) use ($c, $works): void {
            $c->parallel($works);
        }, SPAWNS));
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
        'get_ns' => $net($raw['get'], $raw['baseline']),
        'find_hit_ns' => $net($raw['find_hit'], $raw['baseline']),
        'find_miss_ns' => $net($raw['find_miss'], $raw['baseline']),
        'bound_miss_ns' => $net($raw['bound_miss'], $raw['baseline']),
        'with_ns' => $net($raw['with'], $raw['baseline_call']),
        'slot_get_ns' => $net($raw['slot_get'], $raw['baseline']),
        'slot_set_ns' => $net($raw['slot_set'], $raw['baseline']),
        'spawn_ns' => round($raw['spawn_empty'], 1),
        'spawn_delta_ns' => round($raw['spawn_populated'] - $raw['spawn_empty'], 1),
    ];
}

foreach ($report as $mode => $figures) {
    $assert($figures['get_ns'] < GATE_NS, "{$mode}: get_ns {$figures['get_ns']} < " . GATE_NS);
    $assert($figures['find_miss_ns'] < GATE_NS, "{$mode}: find_miss_ns {$figures['find_miss_ns']} < " . GATE_NS);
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
    foreach (['get_ns', 'find_miss_ns'] as $metric) {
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
