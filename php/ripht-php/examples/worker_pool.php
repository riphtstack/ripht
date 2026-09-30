<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * WORKER POOL — cross-process work. Several `Runnable` jobs run in REAL
 * FRESH SIBLING PROCESSES (CPU/fault isolation, no parent heap). Each is gated by the
 * far allowlist the app's boot file builds (an undeclared job is Refused, never run),
 * and the boot file — evaluated once in every child — DERIVES the far scope by carrying
 * a freshly rebuilt dependency from the `Boot` and the app's config slice (a forked live
 * handle would corrupt, so nothing is inherited). A job binds its typed
 * dependency from the far scope's `WorkerEnv` at dispatch. Results come back as
 * `Completion`s to classify. Straight-line, no async/await.
 *
 * Run (from php/ripht-php):
 *   bin/ripht run examples/worker_pool.php
 *   composer run example:worker_pool
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Outcome\Refused;
use Ripht\Contract\Runnable;
use Ripht\Examples\WorkerPool\ForbiddenJob;
use Ripht\Examples\WorkerPool\ScaleJob;
use Ripht\Runtime\Runtime;

/**
 * @return array{results: list<int>, refused: bool}
 */
function worker_pool_demo(): array
{
    $results = [];
    $refused = false;

    /**
     * The app's boot file supplies the far allowlist (its Registry) and the base
     * environment; its config slice carries the multiplier factor.
     */
    $runtime = new Runtime(
        apps: Apps::single(new AppEntry(__DIR__ . '/WorkerPool/boot.php', config: ['factor' => 10])),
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
