<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Contract\Context as ContextContract;
use Ripht\Contract\Runtime as RuntimeContract;
use Ripht\Registry;

/**
 * The entry point: boot the Scheduler, make the root Context, run `$main` as the
 * root fiber, drive to completion, return its value. `Runtime::deterministic()`
 * gives the virtual-time construction for reproducible tests.
 *
 * The `Registry` and `onScopeDerived` inputs belong to the Runtime, not to any
 * capability bag: the registry is the process-crossing allowlist the root context
 * (and every descendant, immutably) carries for `runProcess`, and `onScopeDerived`
 * is the derivation hook fired whenever a scope carries a new value — both are
 * threaded onto the root context here and inherited down the whole tree.
 */
final class Runtime implements RuntimeContract
{
    public function __construct(
        private readonly bool $deterministic = false,
        private readonly ?Registry $registry = null,
        private readonly ?\Closure $onScopeDerived = null,
    ) {}

    public static function deterministic(): self
    {
        return new self(true);
    }

    public function run(callable $main): mixed
    {
        $scheduler = new Scheduler($this->deterministic);
        $root = new Context($scheduler, null, null, $this->registry, $this->onScopeDerived);
        $result = null;

        $fiber = new \Fiber(function () use ($main, $root, $scheduler, &$result): void {
            $current = \Fiber::getCurrent();
            if ($current !== null) {
                /** So main's own parks are cancellable. */
                $scheduler->bindContext($current, $root);
            }
            $result = $main($root);
            /** Structured: the root awaits every child main spawned. */
            $root->join();
        });
        $scheduler->enqueue($fiber);
        $scheduler->run();

        return $result;
    }
}
