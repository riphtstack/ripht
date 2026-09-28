<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * WORKER POOL — cross-process work, non-Consumer. Several `Runnable` jobs run in REAL
 * FRESH SIBLING PROCESSES (CPU/fault isolation, no parent heap). Each is gated by the
 * far allowlist the comproot rebuilds (an undeclared job is Refused, never run), and
 * the comproot — re-located by class-string in every child — DERIVES the far scope by
 * carrying a freshly rebuilt dependency from `ReproducingFacts` + the config snapshot
 * (a forked live handle would corrupt, so nothing is inherited). A job binds its typed
 * dependency from the far scope's `WorkerEnv` at dispatch. Results come back as
 * `Completion`s to classify. Straight-line, no async/await.
 *
 * Run (from the ripht-php crate root):
 *   ./target/debug/run_php php/examples/worker_pool.php
 *   composer -d php run example:worker_pool
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Outcome\Refused;
use Ripht\Contract\Runnable;
use Ripht\Examples\WorkerPool\ForbiddenJob;
use Ripht\Examples\WorkerPool\ScaleJob;
use Ripht\Examples\WorkerPool\WorkerComproot;
use Ripht\Runtime\Runtime;

/**
 * @return array{results: list<int>, refused: bool}
 */
function worker_pool_demo(): array
{
    $results = [];
    $refused = false;

    /**
     * The comproot supplies the far allowlist (its Registry) and the base environment;
     * the config snapshot carries the multiplier factor, and the autoload path lets a
     * fresh child re-locate the comproot and jobs.
     */
    $runtime = new Runtime(
        registry: new WorkerComproot()->registry(),
        comprootClass: WorkerComproot::class,
        configSnapshot: ['factor' => 10],
        autoloadPath: __DIR__ . '/../vendor/autoload.php',
    );

    $runtime->run(static function (Context $c) use (&$results, &$refused): void {
        /**
         * Fan several jobs across sibling processes concurrently. parallelProcess
         * returns the raw runProcess result per job — no `parallel` wrapping — so the
         * outcome reads off the properties directly (no `->value->value` unwrap).
         */
        $jobs = array_map(
            static fn (int $v): Runnable => new ScaleJob($v),
            [1, 2, 3, 4],
        );

        foreach ($c->parallelProcess($jobs) as $r) {
            if ($r instanceof Completion && $r->ok) {
                $value = $r->value();
                if (is_int($value)) {
                    $results[] = $value;
                }
            }
        }
        sort($results);

        $refused = $c->runProcess(new ForbiddenJob()) instanceof Refused;
    });

    return ['results' => $results, 'refused' => $refused];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(worker_pool_demo(), JSON_PRETTY_PRINT), "\n";
}
