<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\BootRefused;
use Ripht\Contract\Runtime as RuntimeContract;
use Ripht\Native\Duplex as NativeDuplex;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Refused;
use Ripht\Unwind;

/**
 * The entry point: boot the Scheduler, make the root Context, run `$main` as the
 * root fiber, drive to completion, return its value. An `Unwind($v)` from `$main`
 * returns `$v`; any other throw from `$main` cancels the tree, awaits and reaps it,
 * then leaves `run()`. `Runtime::deterministic()` gives the virtual-time
 * construction for reproducible tests. On a host that registers the `signals`
 * endpoint, SIGINT and SIGTERM cancel the root with `Interrupt` and `Terminate`.
 *
 * A `CancelSignal` whose cause is `Interrupt` or `Terminate` that leaves `run()` and is
 * never caught ends the process quietly, with status 130 or 143, after the tree is reaped:
 * no fatal error and no trace, whether `Context::interrupt()` or a signal cancelled the
 * root. A caller of `run()` can still catch it; every other cause leaves `run()` as before.
 *
 * `idle` installs the scheduler idle notification ({@see Idle}): its callback runs on the
 * loop once per idle period that lasts at least its threshold. If an absolute idle due
 * point exceeds the integer clock, the run cancels, drains, and reaps the root tree before
 * throwing {@see ClockRefused}.
 *
 * `heldClockLimit` bounds, in real seconds, how long a duplex that holds the deterministic
 * clock explicitly ({@see \Ripht\Duplex::holdTime}) may keep the loop waiting without input;
 * the fibers parked on it then resume with a `ReactorFault`. The real clock ignores it.
 *
 * `wallFromNs` is the nanoseconds the deterministic wall clock had already run at start;
 * `Scheduler::wallNs()` reads the virtual clock plus it, and refuses on a real runtime.
 *
 * `onScopeDerived`, `onTeardownFault`, and the declared `apps` belong to the Runtime,
 * not to any capability bag, and are threaded onto the root context and inherited down
 * the whole tree. `onScopeDerived` is the derivation hook fired whenever a scope carries
 * a new value. `apps` names the boot files this Runtime can run: the root boots `main`,
 * and `runProcess` crosses into any declared app by name, carrying only that app's
 * config slice and secret keys. With no apps, `$main` runs bare and every `runProcess`
 * is refused parent-side.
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
    public function __construct(
        private readonly bool $deterministic = false,
        private readonly ?\Closure $onScopeDerived = null,
        private readonly ?\Closure $onTeardownFault = null,
        private readonly ?Apps $apps = null,
        private readonly ?Idle $idle = null,
        private readonly float $heldClockLimit = 10.0,
        private readonly int $wallFromNs = 0,
    ) {
        if ($wallFromNs < 0) {
            throw ClockRefused::wallFrom($wallFromNs);
        }
        $ns = $heldClockLimit * 1_000_000_000;
        if (!($ns >= 1.0 && $ns < (float) PHP_INT_MAX)) {
            throw ClockRefused::heldLimit($heldClockLimit);
        }
    }

    /**
     * The virtual-clock Runtime for reproducible tests.
     *
     * `$wallFromNs` is how many nanoseconds the virtual wall clock had already run when the
     * runtime starts: {@see Scheduler::wallNs()} reads the virtual clock plus it.
     *
     * @throws ClockRefused when `$heldClockLimit` is not a positive, finite duration of at
     *         least one nanosecond, or `$wallFromNs` is negative
     */
    public static function deterministic(float $heldClockLimit = 10.0, int $wallFromNs = 0): self
    {
        return new self(true, heldClockLimit: $heldClockLimit, wallFromNs: $wallFromNs);
    }

    public function run(callable $main): mixed
    {
        return $this->drive($main, $this->apps, $this->apps?->get(Apps::MAIN));
    }

    /**
     * Run `$main` on a root that declares `$apps` for `runProcess` but boots none of them.
     * A fork child declares the app it was booted from this way, because
     * {@see ForkCore::produce} boots that app inside the child's reply handling.
     *
     * @internal
     */
    public function runDeclaring(Apps $apps, callable $main): mixed
    {
        return $this->drive($main, $apps, null);
    }

    /** `$apps` are declared on the root; `$boots` is the app `$main` runs under, if any. */
    private function drive(callable $main, ?Apps $apps, ?AppEntry $boots): mixed
    {
        $scheduler = new Scheduler(
            $this->deterministic,
            heldClockLimitNs: (int) ($this->heldClockLimit * 1_000_000_000),
            wallFromNs: $this->wallFromNs,
        );
        $root = new Context(
            $scheduler,
            null,
            null,
            $this->onScopeDerived,
            $this->onTeardownFault,
            $apps,
        );
        $scheduler->adoptRoot($root);
        $scope = $boots === null ? $root : $this->bootScope($root, $boots);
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
                $error instanceof CancelSignal
                    ? $root->cancelWith($error->cause)
                    : $root->cancel();
                $this->await($scope, $root);
            } finally {
                if ($current !== null) {
                    $scheduler->unbindContext($current);
                }
            }
        }, null);
        $scheduler->enqueue($fiber);
        if ($this->idle !== null) {
            $scheduler->onIdle($this->idle->afterNs, $this->idle->callback);
        }
        $this->watchSignals($scheduler, $root);
        $schedulerFailure = null;
        try {
            try {
                $scheduler->run();
            } catch (ClockRefused $error) {
                $schedulerFailure = $error;
                $scheduler->disableIdle();
                $root->cancel();
                $scheduler->run();
            }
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
        $scheduler->releaseRoot();

        if ($schedulerFailure !== null) {
            throw $schedulerFailure;
        }
        if ($thrown !== null) {
            if ($thrown instanceof CancelSignal) {
                self::exitQuietlyIfUncaught($thrown);
            }
            throw $thrown;
        }

        return $result;
    }

    /**
     * Arrange for an interrupt or terminate that leaves `run()` uncaught to end the process
     * with the shell's status for that signal, 130 or 143, and no output. The tree is reaped
     * by now, so every `onReap` hook and close has run. The handler chains to the one it
     * replaces: any other uncaught throwable reaches that handler, or with none, PHP's own
     * fatal error report, unchanged. A caller that catches the signal never reaches it.
     */
    private static function exitQuietlyIfUncaught(CancelSignal $signal): void
    {
        $status = match ($signal->cause) {
            CancelCause::Interrupt => 130,
            CancelCause::Terminate => 143,
            default => null,
        };
        if ($status === null) {
            return;
        }

        $previous = set_exception_handler(null);
        set_exception_handler(static function (\Throwable $uncaught) use ($signal, $status, $previous): void {
            if ($uncaught === $signal) {
                exit($status);
            }
            if ($previous === null) {
                throw $uncaught;
            }
            $previous($uncaught);
        });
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
     * The scope `$main` runs under when the root boots `main`, exactly as a crossing boots its
     * app: build the `Boot` from `main`'s config slice through the one shared
     * {@see FactsBuilder}, load the boot file through {@see BootFile} (once per process), call
     * the app's env closure with no crossed overrides, and derive a carried child for the
     * result — while the bare root stays the supervision arbiter. With no apps, `$main` runs
     * bare on the root and `carried()` is `null`.
     *
     * A boot file that is missing, returns no `App`, throws, or loads itself is a boot
     * error, thrown as {@see BootRefused}, never a silent fallback to a bare root.
     */
    private function bootScope(Context $root, AppEntry $entry): Context
    {
        $boot = FactsBuilder::build($entry->config);
        $app = BootFile::load($entry->path, $boot);
        if ($app instanceof Refused) {
            throw BootRefused::from($app, $entry->path, BootFile::fault($entry->path));
        }

        return $root->withCarried(($app->env)($boot, null));
    }
}
