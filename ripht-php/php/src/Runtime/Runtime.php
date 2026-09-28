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
 * The `Registry`, `onScopeDerived`, and the three fork inputs belong to the Runtime,
 * not to any capability bag: the registry is the process-crossing allowlist the root
 * context (and every descendant, immutably) carries for `runProcess`, and
 * `onScopeDerived` is the derivation hook fired whenever a scope carries a new value.
 * The fork inputs — `comprootClass` (the re-locatable composition-root class-string a
 * fresh child re-locates and runs), `configSnapshot` (the host-materialized config the
 * child's comproot consumes as data, never re-read from disk), and `autoloadPath` (the
 * app autoloader the child requires before resolving the comproot) — are what a
 * `runProcess` child needs to rebuild its world with no parent heap. All are threaded
 * onto the root context here and inherited down the whole tree.
 */
final class Runtime implements RuntimeContract
{
    /** @param array<string, mixed> $configSnapshot */
    public function __construct(
        private readonly bool $deterministic = false,
        private readonly ?Registry $registry = null,
        private readonly ?\Closure $onScopeDerived = null,
        private readonly ?string $comprootClass = null,
        private readonly array $configSnapshot = [],
        private readonly ?string $autoloadPath = null,
    ) {}

    public static function deterministic(): self
    {
        return new self(true);
    }

    public function run(callable $main): mixed
    {
        $scheduler = new Scheduler($this->deterministic);
        $root = new Context(
            $scheduler,
            null,
            null,
            $this->registry,
            $this->onScopeDerived,
            $this->comprootClass,
            $this->configSnapshot,
            $this->autoloadPath,
        );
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
        /**
         * Structured close of the WHOLE tree: once the loop has drained every fiber,
         * reap the root (its own `onReap`) and cascade to the bare scopes `$main`
         * derived (`child`/`withCarried`/`withDeadline`), which have no run-framed reap
         * of their own. Runs after the loop so a scope's teardown sees its subtree done.
         */
        $root->reapAsRoot();

        return $result;
    }
}
