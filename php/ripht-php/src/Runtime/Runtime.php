<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Contract\Comproot;
use Ripht\Contract\Runtime as RuntimeContract;
use Ripht\Native\Duplex as NativeDuplex;
use Ripht\Outcome\CancelCause;
use Ripht\Registry;
use Ripht\Unwind;

/**
 * The entry point: boot the Scheduler, make the root Context, run `$main` as the
 * root fiber, drive to completion, return its value. An `Unwind($v)` from `$main`
 * returns `$v`; any other throw from `$main` cancels the tree, awaits and reaps it,
 * then leaves `run()`. `Runtime::deterministic()` gives the virtual-time
 * construction for reproducible tests. On a host that registers the `signals`
 * endpoint, SIGINT and SIGTERM cancel the root with `Interrupt` and `Terminate`.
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
 *
 * `secretKeys` rides ALONGSIDE `configSnapshot` but is a SEPARATE manifest, not a facts
 * field: it names the config keys whose values are secret, so an egress/redaction step
 * ({@see \Ripht\Config\Redact}) can mask them before a trace or dump leaves the process.
 * The comproot never reads it — it is absent from `ReproducingFacts` — so it is threaded
 * onto the context and crossed beside `config_snapshot` in the fork init frame so a
 * fork child's traces can redact too.
 *
 * `onTeardownFault` is the DUAL of `onScopeDerived`: a Runtime-level diagnostic sink,
 * wired here and threaded onto the root context (inherited immutably down the whole tree,
 * exactly like `onScopeDerived`). It receives the faulting scope's `spl_object_id` (an int
 * discriminator, dual to {@see \Ripht\Progress}'s `$source`, NOT the live mid-teardown scope)
 * and the teardown hook's swallowed fault as a recorded-value {@see \Ripht\Outcome\FaultSnapshot}
 * (args-dropped, never the live throwable), so {@see Context::reap} records the fault instead of
 * dropping it silently. It is observability only — teardown still attempts and completes every
 * `onReap` hook, never rethrows, and the sink must record-and-return promptly (no block; see
 * SURFACE.md).
 */
final class Runtime implements RuntimeContract
{
    /**
     * @param array<string, mixed> $configSnapshot
     * @param list<string> $secretKeys the config keys whose values are secret — egress
     *        metadata for redaction, never read by the comproot
     */
    public function __construct(
        private readonly bool $deterministic = false,
        private readonly ?Registry $registry = null,
        private readonly ?\Closure $onScopeDerived = null,
        private readonly ?\Closure $onTeardownFault = null,
        private readonly ?string $comprootClass = null,
        private readonly array $configSnapshot = [],
        private readonly array $secretKeys = [],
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
            $this->onTeardownFault,
            $this->comprootClass,
            $this->configSnapshot,
            $this->secretKeys,
            $this->autoloadPath,
        );
        $scope = $this->bootScope($root);
        $result = null;
        $thrown = null;

        $fiber = $scheduler->fiber(function () use ($main, $root, $scope, $scheduler, &$result, &$thrown): void {
            $current = \Fiber::getCurrent();
            if ($current !== null) {
                /** `$main` runs under the scope it is handed, so its parks cancel with that scope. */
                $scheduler->bindContext($current, $scope);
            }
            /**
             * Structured close of the root fiber. A return or an `Unwind` is a success:
             * every child `$main` spawned is awaited, never cancelled. Any other throw
             * cancels the whole tree first, then awaits it, so a long-lived child cannot
             * hold `run()` open; the throw is rethrown once the tree is reaped.
             */
            try {
                $result = $main($scope);
                $this->await($scope, $root);
            } catch (Unwind $unwind) {
                $result = $unwind->value;
                $this->await($scope, $root);
            } catch (\Throwable $error) {
                $thrown = $error;
                $root->cancel();
                $this->await($scope, $root);
            }
        }, null);
        $scheduler->enqueue($fiber);
        $this->watchSignals($scheduler, $root);
        try {
            $scheduler->run();
        } finally {
            $scheduler->unwatchSignals();
        }
        /**
         * Structured close of the WHOLE tree: once the loop has drained every fiber,
         * reap the root (its own `onReap`) and cascade to the bare scopes `$main`
         * derived (`child`/`withCarried`/`withDeadline`), which have no run-framed reap
         * of their own. Runs after the loop so a scope's teardown sees its subtree done.
         */
        $root->reapAsRoot();

        if ($thrown !== null) {
            throw $thrown;
        }

        return $result;
    }

    /**
     * Subscribe the loop to the host's `signals` endpoint: each SIGINT or SIGTERM the host
     * observes cancels the root with `Interrupt` or `Terminate`, every parked fiber releases
     * with that cause, and `run()` rethrows it as a `CancelSignal`. A deterministic Runtime
     * never subscribes, and a host without the endpoint leaves the loop without signals.
     *
     * With a handle open, `$main` starts once the host acknowledged the subscription, or
     * after at most 250 ms without the acknowledgement: from then on a signal is framed to
     * the loop, never a forced exit. A run with no handle does not wait.
     */
    private function watchSignals(Scheduler $scheduler, Context $root): void
    {
        if ($this->deterministic) {
            return;
        }
        $handle = new NativeDuplex()->tryOpen('signals');
        if ($handle === null) {
            return;
        }
        $scheduler->watchSignals($handle, static function (CancelCause $cause) use ($root): void {
            $root->cancelWith($cause);
        });
        $scheduler->awaitSignalSubscription();
    }

    /** Await the children spawned on `$main`'s scope, then those spawned on the root. */
    private function await(Context $scope, Context $root): void
    {
        $scope->join();
        if ($scope !== $root) {
            $root->join();
        }
    }

    /**
     * The scope `$main` runs under. With a comproot on the Runtime, the ROOT mirrors a
     * fork child: require the app autoloader (idempotent — a no-op at root, where the app
     * is already loaded), build the SAME `ReproducingFacts` a fork would via the one
     * shared {@see FactsBuilder}, invoke the comproot for the base `Env`, and derive a
     * carried child for it — so the root has a base `Env` exactly as {@see ForkCore}
     * gives a far unit one under `$host->withCarried($farEnv)`, while the bare root stays
     * the supervision arbiter. With NO comproot, `$main` runs bare on the root and
     * `carried()` is `null` — the legitimate no-comproot mode.
     *
     * A comproot class with no autoload path (or one that is not a `Comproot`) is a BOOT
     * ERROR, never a silent fallback: the carried-`Env` model is the whole point of
     * naming a comproot.
     */
    private function bootScope(Context $root): Context
    {
        if ($this->comprootClass === null) {
            return $root;
        }
        if ($this->autoloadPath === null) {
            throw new \LogicException('Runtime with a comproot class requires an autoloadPath to boot the base Env');
        }
        require_once $this->autoloadPath;

        $comprootClass = $this->comprootClass;
        if (!class_exists($comprootClass)) {
            throw new \LogicException('Runtime comproot class does not exist: ' . $comprootClass);
        }
        $comproot = new $comprootClass();
        if (!$comproot instanceof Comproot) {
            throw new \LogicException('Runtime comproot class is not a Comproot: ' . $comprootClass);
        }

        $baseEnv = $comproot(FactsBuilder::build($this->configSnapshot, $this->autoloadPath), null);

        return $root->withCarried($baseEnv);
    }
}
