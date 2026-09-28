<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Contract\Cancelled;
use Ripht\Contract\CancelCause;
use Ripht\Contract\Channel;
use Ripht\Contract\Completed;
use Ripht\Contract\Completion;
use Ripht\Contract\Context as ContextContract;
use Ripht\Contract\HostFault;
use Ripht\Contract\Refused;
use Ripht\Contract\Runnable;
use Ripht\Contract\SelectResult;
use Ripht\Contract\Threw;
use Ripht\Native\Reactor;
use Ripht\Native\ReactorFault;
use Ripht\Registry;
use Ripht\Unwind;
use Ripht\Wire;

/**
 * The supervision context + nursery (implements the ratified surface), on the
 * Scheduler. Straight-line, no await: `spawn` fires a nursery-bound fiber;
 * `parallel` waits by suspending the caller. Structured by construction — a
 * context awaits its children before it concludes (no orphans).
 *
 * A context carries ONE opaque value (see `carried`/`withCarried`): a `mixed`
 * payload the consumer owns and types, resolved nearest-ancestor-first. Core never
 * inspects, keys, or types it — the consumer binds its typed dependencies from
 * `carried()` at dispatch through its own factory, and never reads `carried()`
 * inside a unit body. The `Registry` is a separate, core-owned field: the
 * process-crossing allowlist `runProcess` gates on, inherited immutably down the
 * tree (a child can never widen it).
 *
 * Supervision (C3): every work settles as a raw `Completion` — `Completed` |
 * `Cancelled` | `Threw` (unit body) | `HostFault` (reactor/host, distinct). Cancel
 * is an EVENT: a cancelled context releases its parked fibers through the scheduler
 * (deadline / explicit / parent / sibling-fault), `onReap` teardown runs on every
 * path, and a fault in `parallel` cancels its live siblings.
 */
final class Context implements ContextContract
{
    private bool $cancelled = false;

    private ?CancelCause $cancelCause = null;

    /** @var list<callable> LIFO teardown */
    private array $reapHooks = [];

    /** The opaque value carried on THIS scope; the consumer owns its type. */
    private mixed $carried = null;

    /** Whether this scope sets `$carried` itself, or defers to the nearest ancestor that does. */
    private bool $carriedSet = false;

    private int $liveChildren = 0;

    /** @var ?\Fiber<mixed, mixed, mixed, mixed> */
    private ?\Fiber $closer = null;

    public function __construct(
        private readonly Scheduler $scheduler,
        private readonly ?self $parent = null,
        private readonly ?int $deadlineAt = null,
        private readonly ?Registry $registry = null,
        private readonly ?\Closure $onScopeDerived = null,
    ) {}

    public function spawn(callable $work): void
    {
        $this->liveChildren++;
        $child = $this->newChild();
        $fiber = new \Fiber(function () use ($work, $child): void {
            /** Fire: completion dropped (supervision surfacing is C3). */
            $this->runFramed($work, $child);
            $this->childCompleted();
        });
        $this->scheduler->enqueue($fiber);
    }

    public function parallel(array $works, ?int $maxInFlight = null): array
    {
        $total = count($works);
        if ($total === 0) {
            return [];
        }

        /** @var list<?Completion> $results */
        $results = array_fill(0, $total, null);
        $limit = ($maxInFlight !== null && $maxInFlight > 0) ? min($maxInFlight, $total) : $total;
        $next = 0;
        $done = 0;
        /**
         * `Runtime::run` always drives `$main` inside a fiber, so `parallel` runs
         * inside one too; suspending the caller until the works settle only makes
         * sense from a fiber. Without one the caller would get back a list of
         * never-filled nulls falsely typed as completions — fail loudly instead.
         */
        $parent = \Fiber::getCurrent()
            ?? throw new \LogicException('Context::parallel must run inside a scheduled fiber');
        $nursery = $this->newChild();

        $launch = function () use (&$launch, &$next, &$done, &$results, $total, $works, $nursery, $parent): void {
            $index = $next;
            $next++;
            $child = $nursery->newChild();
            $work = $works[$index];
            $fiber = new \Fiber(function () use ($work, $child, $index, &$results, &$done, &$next, $total, $parent, $nursery, &$launch): void {
                $completion = $this->runFramed($work, $child);
                $results[$index] = $completion;
                /**
                 * A fault in one work tears the nursery down: live siblings release
                 * as Cancelled(SiblingFault), not-yet-started ones short-circuit.
                 */
                if ($completion instanceof Threw || $completion instanceof HostFault) {
                    $nursery->cancelWith(CancelCause::SiblingFault);
                }
                $done++;
                if ($next < $total) {
                    $launch();
                }
                if ($done === $total) {
                    $this->scheduler->enqueue($parent);
                }
            });
            $this->scheduler->enqueue($fiber);
        };

        for ($i = 0; $i < $limit; $i++) {
            $launch();
        }
        \Fiber::suspend();

        /**
         * Every slot is filled by the time the last child resumes us above.
         *
         * @var list<Completion> $results
         */
        return $results;
    }

    public function child(): ContextContract
    {
        return $this->newChild();
    }

    public function withDeadline(float $seconds): ContextContract
    {
        $at = $this->scheduler->now() + (int) (max(0.0, $seconds) * 1_000_000_000);
        $min = $this->deadlineAt === null ? $at : min($this->deadlineAt, $at);

        return new self($this->scheduler, $this, $min, $this->registry, $this->onScopeDerived);
    }

    /**
     * A concrete child on the same scheduler, inheriting this context's deadline
     * (internal, self-typed). The `Registry` and the derivation hook are COPIED into
     * every child, never referenced through the parent: that is what makes the
     * registry immutable down the chain — a child holds its own copy and has no way
     * to widen the allowlist it inherited.
     */
    private function newChild(): self
    {
        return new self($this->scheduler, $this, $this->deadlineAt, $this->registry, $this->onScopeDerived);
    }

    public function cancel(): void
    {
        $this->cancelWith(CancelCause::Explicit);
    }

    /** Cancel this context with a known cause (internal — `parallel` uses SiblingFault). */
    public function cancelWith(CancelCause $cause): void
    {
        $this->cancelled = true;
        $this->cancelCause ??= $cause;
    }

    public function cancelled(): bool
    {
        if ($this->cancelled) {
            return true;
        }
        if ($this->deadlineAt !== null && $this->scheduler->now() >= $this->deadlineAt) {
            return true;
        }

        return $this->parent?->cancelled() ?? false;
    }

    /**
     * WHY this context is cancelled, resolved from the nearest cancelled/deadlined
     * point in the chain. A deadline (own or inherited) reads as `Deadline`; an
     * ancestor's explicit cancel reads as `ParentCancel` for a descendant; a
     * `SiblingFault` teardown keeps its cause down the subtree.
     */
    public function effectiveCancelCause(): ?CancelCause
    {
        if ($this->deadlineAt !== null && $this->scheduler->now() >= $this->deadlineAt) {
            return CancelCause::Deadline;
        }
        if ($this->cancelled) {
            return $this->cancelCause ?? CancelCause::Explicit;
        }

        $inherited = $this->parent?->effectiveCancelCause();
        if ($inherited === null) {
            return null;
        }

        return $inherited === CancelCause::Explicit ? CancelCause::ParentCancel : $inherited;
    }

    /** The absolute monotonic-ns deadline of this context, or null when unbounded. */
    public function deadlineAt(): ?int
    {
        return $this->deadlineAt;
    }

    public function remaining(): float
    {
        if ($this->deadlineAt === null) {
            return INF;
        }
        $left = $this->deadlineAt - $this->scheduler->now();

        return $left > 0 ? $left / 1_000_000_000 : 0.0;
    }

    public function onReap(callable $hook): void
    {
        $this->reapHooks[] = $hook;
    }

    /**
     * The opaque value carried on this scope, resolved NEAREST-ANCESTOR-first: this
     * scope's own value when it set one, otherwise the closest ancestor that did, or
     * `null` when nothing on the chain carries anything. Core returns the payload
     * untouched — it never inspects, keys, or types it. A consumer binds its typed
     * dependencies from this value at DISPATCH (through its own factory) and never
     * reads it inside a unit body.
     */
    public function carried(): mixed
    {
        if ($this->carriedSet) {
            return $this->carried;
        }

        return $this->parent?->carried();
    }

    /**
     * Derive a real child scope-tree node (via `newChild`, so it is supervised and
     * inherits this scope's deadline, registry, and derivation hook) whose carried
     * slot is SET to `$value`, then fire the tree's `onScopeDerived(parent, child)`
     * hook so a derivation is observable. The child shadows this scope's carried
     * value for its own subtree only; this scope is untouched. The value stays
     * opaque — core never looks inside it.
     */
    public function withCarried(mixed $value): ContextContract
    {
        $child = $this->newChild();
        $child->carried = $value;
        $child->carriedSet = true;
        if ($this->onScopeDerived !== null) {
            ($this->onScopeDerived)($this, $child);
        }

        return $child;
    }

    /** @return Channel<mixed> */
    public function channel(int $capacity): Channel
    {
        return new namespace\Channel($this->scheduler, max(0, $capacity));
    }

    /** @param Channel<mixed> ...$channels */
    public function select(Channel ...$channels): SelectResult
    {
        $concrete = [];
        foreach ($channels as $channel) {
            if (!$channel instanceof namespace\Channel) {
                throw new \LogicException('Context::select requires channels created by Context::channel');
            }
            $concrete[] = $channel;
        }

        return namespace\Channel::select($concrete, $this->scheduler);
    }

    /**
     * Run a `Runnable` in a REAL sibling process (fork — CPU/fault isolation, the
     * honest home for off-carrier PHP). It projects the unit, crosses to a forked
     * child over a reactor socket pair, and the child rehydrates it through the
     * context's `Registry` (gated) and runs it in its OWN `Runtime` — so the far
     * side gets a full scheduler + context and its `Completion` (Completed / Threw /
     * Cancelled / HostFault) is projected back and returned here. An ungranted unit
     * is `Refused` and NEVER runs. The calling fiber PARKS on the child's reply, so
     * every other fiber keeps running while the subprocess works.
     *
     * The child's root context is FRESH — it deliberately does NOT inherit the
     * parent's live dependencies (a forked DB/socket handle would corrupt). So a
     * Runnable that needs dependencies gets them via `$bootstrap($far): Context`,
     * which runs in the child on the fresh root and DERIVES the far scope by
     * carrying freshly REBUILT instances (`return $far->withCarried(new Env(...))`).
     * The bootstrap is fork-inherited (not projected), so it must build fresh
     * instances, never close over a live parent handle — the composition root, re-run
     * in the child. It returns the scope the Runnable then runs under.
     *
     * Requires a `Registry` on the Runtime (the far tier's allowlist), inherited
     * immutably onto this context.
     */
    public function runProcess(Runnable $work, ?callable $bootstrap = null): Completion|Refused
    {
        $registry = $this->registry;
        if (!$registry instanceof Registry) {
            throw new \LogicException('Context::runProcess requires a Registry on the Runtime');
        }

        $scheduler = $this->scheduler;
        $wire = Wire::project($work);
        $started = $scheduler->now();
        $pipe = $scheduler->pipe();

        $pid = pcntl_fork();
        if ($pid === -1) {
            $scheduler->closeHandle($pipe['read']);
            $scheduler->closeHandle($pipe['write']);

            return new HostFault('fork_failed', $wire['id'], $started, $scheduler->now());
        }

        if ($pid === 0) {
            /**
             * CHILD: rehydrate-gated, run in a fresh Runtime, project the result back
             * over the inherited write end, then hard-exit BEFORE any PHP shutdown.
             */
            $rebuilt = $registry->rehydrate($wire);
            if ($rebuilt instanceof Runnable) {
                $result = new Runtime()->run(
                    static function (ContextContract $far) use ($rebuilt, $bootstrap): Completion {
                        /** The bootstrap DERIVES the far scope (fresh rebuilt deps); no bootstrap runs on the bare root. */
                        $scope = $bootstrap !== null ? $bootstrap($far) : $far;

                        return $scope->parallel(
                            [static fn (ContextContract $inner): mixed => $rebuilt($inner)],
                        )[0];
                    },
                );
                $reply = self::encodeCompletion(
                    $result instanceof Completion ? $result : new HostFault('no_completion'),
                );
            } else {
                $reply = self::encodeRefused(
                    $rebuilt instanceof Refused ? $rebuilt : new Refused($wire['class'], 'not_runnable'),
                );
            }
            new Reactor()->write($pipe['write'], $reply);
            /** No engine shutdown in the fork. */
            posix_kill(posix_getpid(), SIGKILL);
        }

        /** PARENT: park until the child replies, read it, reap the child, decode. */
        $scheduler->closeHandle($pipe['write']);
        try {
            $scheduler->parkOnReadable($pipe['read']);
            $reply = $scheduler->fdRead($pipe['read'], 65536);
        } catch (\Throwable $error) {
            /**
             * A deadline/cancel (or any reactor fault) released the park before the
             * child replied: the child may still be running with the read-end fd
             * still open. Kill it, reap it, and close the fd before the throw
             * unwinds — no leaked fd, no zombie, no child left running.
             */
            posix_kill($pid, SIGKILL);
            pcntl_waitpid($pid, $status);
            $scheduler->closeHandle($pipe['read']);

            throw $error;
        }
        $scheduler->closeHandle($pipe['read']);
        pcntl_waitpid($pid, $status);

        return $this->decodeReply($reply, $wire['id'], $started, $scheduler->now());
    }

    /**
     * Run several `Runnable`s cross-process CONCURRENTLY — one fiber per work, each
     * calling `runProcess`, all forked and in flight at once. Every fiber parks on
     * its child's reply, so the subprocesses run in parallel; a done-counter resumes
     * the calling fiber once the last reply lands. Results are positional and FLAT:
     * each element is that work's raw `runProcess` return, with no `parallel`-style
     * `Completed` wrapping.
     *
     * @param list<Runnable> $works
     * @param (callable(ContextContract): ContextContract)|null $bootstrap
     * @return list<Completion|Refused>
     */
    public function parallelProcess(array $works, ?callable $bootstrap = null): array
    {
        $total = count($works);
        if ($total === 0) {
            return [];
        }

        /** @var list<Completion|Refused|null> $results */
        $results = array_fill(0, $total, null);
        $done = 0;
        $parent = \Fiber::getCurrent();

        foreach ($works as $index => $work) {
            $fiber = new \Fiber(function () use ($work, $bootstrap, $index, &$results, &$done, $total, $parent): void {
                $results[$index] = $this->runProcess($work, $bootstrap);
                $done++;
                if ($done === $total && $parent !== null) {
                    $this->scheduler->enqueue($parent);
                }
            });
            $this->scheduler->enqueue($fiber);
        }

        if ($parent !== null) {
            \Fiber::suspend();
        }

        /** @var list<Completion|Refused> $results */
        return $results;
    }

    /** Project a settled Completion to a wire string (child side). */
    private static function encodeCompletion(Completion $completion): string
    {
        $payload = match (true) {
            $completion instanceof Completed => ['kind' => 'completed', 'value' => $completion->value],
            $completion instanceof Threw => [
                'kind' => 'threw',
                'class' => $completion->class,
                'message' => $completion->message,
            ],
            $completion instanceof Cancelled => [
                'kind' => 'cancelled',
                'cause' => $completion->cause->name,
                'detail' => $completion->detail,
            ],
            $completion instanceof HostFault => ['kind' => 'hostfault', 'reason' => $completion->reason],
            default => ['kind' => 'hostfault', 'reason' => 'unknown_completion'],
        };

        try {
            return json_encode($payload, JSON_THROW_ON_ERROR);
        } catch (\JsonException) {
            /** A non-wire-safe return value can't cross back — surface as HostFault. */
            return json_encode(['kind' => 'hostfault', 'reason' => 'return_not_wire_safe'], JSON_THROW_ON_ERROR);
        }
    }

    private static function encodeRefused(Refused $refused): string
    {
        return json_encode(
            ['kind' => 'refused', 'class' => $refused->class, 'reason' => $refused->reason],
            JSON_THROW_ON_ERROR,
        );
    }

    /** Reconstruct the child's reply into a Completion|Refused (parent side). */
    private function decodeReply(string $reply, string $identity, int $started, int $ended): Completion|Refused
    {
        if ($reply === '') {
            return new HostFault('child_no_reply', $identity, $started, $ended);
        }

        try {
            /** @var array{kind?: string, value?: mixed, class?: string, message?: string, cause?: string, detail?: string|null, reason?: string} $data */
            $data = json_decode($reply, true, 512, JSON_THROW_ON_ERROR);
        } catch (\JsonException) {
            return new HostFault('child_reply_corrupt', $identity, $started, $ended);
        }

        return match ($data['kind'] ?? '') {
            'completed' => new Completed($data['value'] ?? null, $identity, $started, $ended),
            'threw' => new Threw(
                $data['class'] ?? 'Throwable',
                $data['message'] ?? '',
                ['contract_violation' => false, 'crossed_process' => true],
                $identity,
                $started,
                $ended,
            ),
            'cancelled' => new Cancelled(
                self::causeFromName($data['cause'] ?? ''),
                $data['detail'] ?? null,
                $identity,
                $started,
                $ended,
            ),
            'refused' => new Refused($data['class'] ?? '', $data['reason'] ?? 'refused'),
            default => new HostFault($data['reason'] ?? 'child_reply_unknown', $identity, $started, $ended),
        };
    }

    /** Map a CancelCause name back to its case (the enum is not backed), defaulting to Explicit. */
    private static function causeFromName(string $name): CancelCause
    {
        foreach (CancelCause::cases() as $case) {
            if ($case->name === $name) {
                return $case;
            }
        }

        return CancelCause::Explicit;
    }

    /** Await this context's spawned children (structured close). */
    public function join(): void
    {
        if ($this->liveChildren > 0) {
            $this->closer = \Fiber::getCurrent();
            \Fiber::suspend();
        }
    }

    private function childCompleted(): void
    {
        $this->liveChildren--;
        if ($this->liveChildren === 0 && $this->closer !== null) {
            $closer = $this->closer;
            $this->closer = null;
            $this->scheduler->enqueue($closer);
        }
    }

    /**
     * Run one work in `$child`, settle it as a raw `Completion`, reap, and return.
     * The four cases the mechanism distinguishes (the consumer classifies `Threw`):
     *   - the work returns          -> `Completed`
     *   - a `CancelSignal` unwinds  -> `Cancelled` (deadline / explicit / parent / sibling)
     *   - a `ReactorFault` unwinds  -> `HostFault` (reactor/host, NOT a unit outcome)
     *   - any other throw           -> `Threw` (the unit body)
     * A work whose context was already cancelled before it started never runs. On
     * every non-success exit the work's own subtree is cancelled then awaited, so a
     * throwing work leaves no live child. `onReap` runs on all four paths.
     */
    private function runFramed(callable $work, self $child): Completion
    {
        $started = $this->scheduler->now();

        if ($child->cancelled()) {
            $completion = new Cancelled(
                $child->effectiveCancelCause() ?? CancelCause::Explicit,
                null,
                null,
                $started,
                $this->scheduler->now(),
            );
            $child->reap($completion);

            return $completion;
        }

        $fiber = \Fiber::getCurrent();
        if ($fiber !== null) {
            $this->scheduler->bindContext($fiber, $child);
        }

        try {
            $value = $work($child);
            $child->join();
            $completion = new Completed($value, null, $started, $this->scheduler->now());
        } catch (Unwind $unwind) {
            /**
             * A control-flow early return, not a fault: unwind straight to here and
             * settle as `Completed` — same as a normal return, so the children are
             * AWAITED (not cancelled). Caught before `Throwable` so it never reads as
             * `Threw`.
             */
            $child->join();
            $completion = new Completed($unwind->value, null, $started, $this->scheduler->now());
        } catch (CancelSignal $signal) {
            $child->cancel();
            $child->join();
            $completion = new Cancelled($signal->cause, $signal->detail, null, $started, $this->scheduler->now());
        } catch (ReactorFault $fault) {
            $child->cancel();
            $child->join();
            $completion = new HostFault($fault->getMessage(), null, $started, $this->scheduler->now());
        } catch (SchedulerFault $fault) {
            $child->cancel();
            $child->join();
            $completion = new HostFault($fault->reason, null, $started, $this->scheduler->now());
        } catch (\Throwable $defect) {
            $child->cancel();
            $child->join();
            $completion = new Threw(
                $defect::class,
                $defect->getMessage(),
                ['contract_violation' => false, 'crossed_process' => false],
                null,
                $started,
                $this->scheduler->now(),
            );
        } finally {
            if ($fiber !== null) {
                $this->scheduler->unbindContext($fiber);
            }
        }
        $child->reap($completion);

        return $completion;
    }

    private function reap(Completion $completion): void
    {
        for ($i = count($this->reapHooks) - 1; $i >= 0; $i--) {
            try {
                ($this->reapHooks[$i])($completion);
            } catch (\Throwable) {
                /** Every hook attempted; failures swallowed at the mechanism level. */
            }
        }
        $this->reapHooks = [];
    }
}
