<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * WORKER POOL — cross-process work, non-Consumer. Several `Runnable` jobs run in
 * real sibling processes (CPU/fault isolation). Each is gated by the Runtime's
 * `Registry` (an undeclared job is Refused, never run), and a far-side `bootstrap`
 * DERIVES the child scope by carrying a freshly rebuilt dependency — the
 * composition root, re-run in the child (a forked live handle would corrupt, so
 * nothing is inherited). A job binds its typed dependency from the far scope's
 * carried `WorkerEnv` at dispatch. The results come back as `Completion`s to classify.
 * Straight-line, no async/await.
 *
 * Run (from the ripht-php crate root):
 *   ./target/debug/run_php php/examples/worker_pool.php
 *   composer -d php run example:worker_pool
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Contract\Refused;
use Ripht\Contract\Runnable;
use Ripht\Registry;
use Ripht\Runtime\Runtime;

/** A dependency rebuilt fresh in each child by the bootstrap (never forked live). */
final class Multiplier
{
    public function __construct(
        private readonly int $factor,
    ) {}

    public function by(int $n): int
    {
        return $n * $this->factor;
    }
}

/**
 * The consumer-owned environment carried on the far scope: an opaque `mixed` to
 * core, a typed shape here. `of()` binds it from the scope's carried value at the
 * dispatch boundary, failing loudly when the bootstrap never established one.
 */
final readonly class WorkerEnv
{
    public function __construct(
        public Multiplier $multiplier,
    ) {}

    public static function of(Context $context): self
    {
        $carried = $context->carried();

        return $carried instanceof self
            ? $carried
            : throw new \LogicException('the WorkerEnv was not established on this scope');
    }
}

/** A job that binds its dependency from the far WorkerEnv — pure, wire-safe ctor args. */
final readonly class ScaleJob implements Runnable
{
    public function __construct(
        public int $value,
    ) {}

    public function __invoke(Context $context): int
    {
        return WorkerEnv::of($context)->multiplier->by($this->value);
    }
}

/** A job the Registry does NOT declare — must be Refused, never run. */
final readonly class ForbiddenJob implements Runnable
{
    public function __invoke(Context $context): string
    {
        return 'should-never-run';
    }
}

/**
 * @return array{results: list<int>, refused: bool}
 */
function worker_pool_demo(): array
{
    $results = [];
    $refused = false;

    $registry = new Registry();
    $registry->declare(ScaleJob::class);
    /** ForbiddenJob intentionally NOT declared. */

    /** The Registry is a Runtime input now — the allowlist the whole tree inherits. */
    new Runtime(registry: $registry)->run(static function (Context $c) use (&$results, &$refused): void {
        /** The composition root re-run in each child: derive the scope carrying a fresh dependency. */
        $bootstrap = static fn (Context $far): Context => $far->withCarried(new WorkerEnv(new Multiplier(10)));

        /**
         * Fan several jobs across sibling processes concurrently. parallelProcess
         * returns the raw runProcess result per job — no `parallel` wrapping — so the
         * outcome reads off the properties directly (no `->value->value` unwrap).
         */
        $jobs = array_map(
            static fn (int $v): Runnable => new ScaleJob($v),
            [1, 2, 3, 4],
        );

        foreach ($c->parallelProcess($jobs, $bootstrap) as $r) {
            if ($r instanceof Completion && $r->ok) {
                $value = $r->value();
                if (is_int($value)) {
                    $results[] = $value;
                }
            }
        }
        sort($results);

        $refused = $c->runProcess(new ForbiddenJob(), $bootstrap) instanceof Refused;
    });

    return ['results' => $results, 'refused' => $refused];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(worker_pool_demo(), JSON_PRETTY_PRINT), "\n";
}
