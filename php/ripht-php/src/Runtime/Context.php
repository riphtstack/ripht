<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Channel\SelectResult;
use Ripht\Contract\Channel;
use Ripht\Contract\Completion;
use Ripht\Contract\Context as ContextContract;
use Ripht\Contract\Projectable;
use Ripht\Contract\Runnable;
use Ripht\Contract\ScopeCarrier;
use Ripht\Local\Unbound;
use Ripht\Native\Forking;
use Ripht\Native\ReactorFault;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Completed;
use Ripht\Outcome\FaultSnapshot;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Refused;
use Ripht\Outcome\Threw;
use Ripht\Progress;
use Ripht\Unwind;
use Ripht\Wire;

/**
 * The supervision context + nursery (implements `Ripht\Contract\Context`), on the
 * Scheduler. Straight-line, no await: `spawn` fires a nursery-bound fiber;
 * `parallel` waits by suspending the caller. Structured by construction — a
 * context awaits its children before it concludes (no orphans).
 *
 * A context carries ONE opaque value (see `carried`/`withCarried`): a `mixed`
 * payload the consumer owns and types, resolved nearest-ancestor-first. Core never
 * inspects, keys, or types it — the consumer binds its typed dependencies from
 * `carried()` at dispatch through its own factory, and never reads `carried()`
 * inside a unit body. The declared `Apps` are a separate, core-owned field: the apps
 * `runProcess` can cross into, inherited immutably down the tree (a child can never
 * add one).
 *
 * Supervision: every work settles as a raw `Completion` — `Completed` |
 * `Cancelled` | `Threw` (unit body) | `HostFault` (reactor/host, distinct). Cancel
 * is an EVENT: a cancelled context releases its parked fibers through the scheduler
 * (deadline / explicit / parent / sibling-fault), `onReap` teardown runs on every
 * path, and a fault in `parallel` cancels its live siblings.
 *
 * @phpstan-import-type Init from ProcessCodec
 * @phpstan-import-type Projected from ProcessCodec
 */
final class Context implements ContextContract
{
    private bool $cancelled = false;

    private ?CancelCause $cancelCause = null;

    /** @var list<callable> LIFO teardown */
    private array $reapHooks = [];

    /**
     * The bare scope-tree children this scope created via `child`/`withCarried`/
     * `withDeadline` (NOT the framed fibers `spawn`/`parallel`/`parallelProcess` mint — those settle
     * their own `Completion` through `runFramed`). A bare node has no run-framed
     * reap of its own, so it exits — and fires its `onReap` teardown — when its
     * CREATING scope reaps, cascaded LIFO from `reap`. That is what makes
     * `$scope->onReap(...)` on a derived scope actually fire.
     *
     * @var list<self>
     */
    private array $scopeChildren = [];

    /** Reaped once: guards the cascade against a double fire on any node. */
    private bool $reaped = false;

    /**
     * Set on the node {@see shielded} creates: the cancel and cause walks
     * ({@see cancelled}, {@see effectiveCancelCause}) stop here, so no cancel above it
     * reaches its subtree.
     */
    private bool $shield = false;

    /**
     * Whether this node's deadline is a shield's grace (its own, or one inherited
     * unchanged from the shield above it), so that its expiry reads as `Grace`.
     */
    private bool $graceBound = false;

    /**
     * The channels this scope made that are still referenced elsewhere; {@see reap} closes
     * them. Weak keys, so a dropped channel leaves no entry. Created on the first `channel()`.
     *
     * @var ?\WeakMap<\Ripht\Runtime\Channel<mixed>, true>
     */
    private ?\WeakMap $channels = null;

    /** The opaque value carried on THIS scope; the consumer owns its type. */
    private mixed $carried = null;

    /** Whether this scope sets `$carried` itself, or defers to the nearest ancestor that does. */
    private bool $carriedSet = false;

    /**
     * The progress sink SET on THIS scope by `withProgress`, or null when this scope
     * sets none and defers to the nearest ancestor that did ({@see progressSink}). The
     * OUTPUT edge, dual to `$carried`'s input edge — resolved nearest-ancestor-first by
     * walking the parent chain, so a deep descendant reports to the same sink with no
     * re-threading, and a nested `withProgress` shadows it for its own subtree only.
     *
     * @var ?Channel<Progress>
     */
    private ?Channel $progress = null;

    private int $liveChildren = 0;

    /**
     * Resumes from a park by fibers whose binding to this context or a descendant has ended;
     * a live binding's count is still on the binding ({@see Scheduler::pendingWakesUnder}).
     */
    private int $wakes = 0;

    /** @var ?\Fiber<mixed, mixed, mixed, mixed> */
    private ?\Fiber $closer = null;

    /**
     * The derivation hook, the teardown-fault sink, and the declared apps are all COPIED
     * into every child, never read through the parent — that is what makes them immutable
     * down the chain, as {@see derive} documents.
     *
     * @param ?\Closure(int, FaultSnapshot, Completion): void $onTeardownFault the Runtime-level
     *        diagnostic sink for a teardown hook's swallowed fault — copied into every child like
     *        `onScopeDerived`, so a deep child's teardown fault reaches the same sink. It receives
     *        the faulting scope's `spl_object_id` (an int DISCRIMINATOR to correlate faults, dual to
     *        {@see Progress}'s `$source` — NOT the live scope, which is mid-teardown and half-torn-down;
     *        handing it out would let a consumer act on a destroying scope), the RECORDED-VALUE
     *        {@see FaultSnapshot} (args-dropped, never the live throwable), and the completion being
     *        reaped. Observability only: {@see reap} never rethrows, and the sink must record-and-return
     *        promptly (see SURFACE.md: no block/park).
     */
    public function __construct(
        private readonly Scheduler $scheduler,
        private readonly ?self $parent = null,
        private readonly ?int $deadlineAt = null,
        private readonly ?\Closure $onScopeDerived = null,
        private readonly ?\Closure $onTeardownFault = null,
        private readonly ?Apps $apps = null,
    ) {}

    /**
     * What `var_dump` and `print_r` show for a scope. A closure dump prints its bound `$this`
     * with every property, and a teardown hook or sink is often a closure bound to a module
     * object that holds secrets, so no closure appears here: the teardown hooks show as a
     * count and each sink as whether it is installed. The parent shows as its object id only,
     * because walking it would dump the whole tree and its hooks again. The scheduler shows as
     * its class name, and the progress sink as whether this scope sets one, since both reach
     * the scheduler's fibers and every other scope. The carried value (resolved the way
     * {@see carried} resolves it) and the apps appear as themselves, so their own
     * `__debugInfo` applies; a carried closure shows as its class name.
     *
     * @return array<string, mixed>
     */
    public function __debugInfo(): array
    {
        $carried = $this->carried();

        return [
            'parent' => $this->parent === null ? null : spl_object_id($this->parent),
            'deadlineAt' => $this->deadlineAt,
            'cancelled' => $this->cancelled,
            'cancelCause' => $this->cancelCause,
            'reaped' => $this->reaped,
            'shield' => $this->shield,
            'scopeChildren' => count($this->scopeChildren),
            'liveChildren' => $this->liveChildren,
            'reapHooks' => count($this->reapHooks),
            'channels' => $this->channels === null ? 0 : count($this->channels),
            'onScopeDerived' => $this->onScopeDerived !== null,
            'onTeardownFault' => $this->onTeardownFault !== null,
            'progress' => $this->progress !== null,
            'carried' => $carried instanceof \Closure ? \Closure::class : $carried,
            'apps' => $this->apps,
            'scheduler' => $this->scheduler::class,
        ];
    }

    public function spawn(callable $work): void
    {
        $this->liveChildren++;
        $child = $this->newChild();
        $fiber = $this->scheduler->fiber(function () use ($work, $child): void {
            /** Fire and forget: the completion is dropped. */
            $this->runFramed($work, $child);
            $this->childCompleted();
        }, Scheduler::currentBindings());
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
        /**
         * The fiber-local record every work inherits is the caller's, read once here: a
         * refill below launches from inside the sibling that just completed, whose
         * record is not the caller's.
         */
        $inherit = Scheduler::currentBindings();

        $launch = function () use (&$launch, &$next, &$done, &$results, $total, $works, $nursery, $parent, $inherit): void {
            $index = $next;
            $next++;
            $child = $nursery->newChild();
            $work = $works[$index];
            $fiber = $this->scheduler->fiber(function () use ($work, $child, $index, &$results, &$done, &$next, $total, $parent, $nursery, &$launch): void {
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
            }, $inherit);
            $this->scheduler->enqueue($fiber);
        };

        for ($i = 0; $i < $limit; $i++) {
            $launch();
        }
        \Fiber::suspend();
        $launch = null;

        /**
         * Every slot is filled by the time the last child resumes us above.
         *
         * @var list<Completion> $results
         */
        return $results;
    }

    public function child(): ContextContract
    {
        return $this->adoptScope($this->newChild());
    }

    public function withDeadline(float $seconds): ContextContract
    {
        $nanoseconds = Scheduler::timerNanoseconds($seconds, 'Context::withDeadline');
        $at = $this->scheduler->deadlineAfter($nanoseconds, 'Context::withDeadline');
        $min = $this->deadlineAt === null ? $at : min($this->deadlineAt, $at);
        $node = $this->derive($min);
        $node->graceBound = $this->graceBound && $min === $this->deadlineAt;

        return $this->adoptScope($node);
    }

    public function shielded(callable $work, float $grace): mixed
    {
        $ns = $grace * 1_000_000_000;
        if (!($ns >= 1.0 && $ns < (float) PHP_INT_MAX)) {
            throw ClockRefused::grace($grace);
        }
        $inherit = Scheduler::currentBindings() ?? throw Unbound::noFiberFor('Context::shielded');
        $caller = \Fiber::getCurrent() ?? throw Unbound::noFiberFor('Context::shielded');

        $at = $this->scheduler->deadlineAfter((int) $ns, 'Context::shielded');
        $enclosing = $this->enclosingShieldDeadline();
        $shield = $this->shieldUntil($enclosing === null ? $at : min($enclosing, $at));
        $shield->graceBound = true;

        $fiber = $this->scheduler->fiber(function () use ($work, $shield, $caller): void {
            $thrown = null;
            $completion = $this->runFramed(static function (self $context) use ($work, &$thrown): mixed {
                try {
                    return $work($context);
                } catch (\Throwable $error) {
                    if (!$error instanceof Unwind) {
                        $thrown = $error;
                    }

                    throw $error;
                }
            }, $shield);
            $this->scheduler->enqueue($caller, $this->shieldOutcome($shield, $completion, $thrown));
        }, $inherit);
        $this->scheduler->enqueue($fiber);

        $settled = \Fiber::suspend();
        if ($settled instanceof Completed) {
            return $settled->value;
        }

        throw $settled instanceof \Throwable ? $settled : new SchedulerFault('shield_unsettled');
    }

    /**
     * What {@see shielded} hands its caller once the unit's frame settled: the `Completed`, or
     * `CancelSignal(Grace)` when the grace ran out first (also while the frame awaited the unit's
     * children), or the object the unit threw. A frame that settles without a throw from the
     * unit and without completing never ran it: the shield's deadline had already passed.
     */
    private function shieldOutcome(self $shield, Completion $completion, ?\Throwable $thrown): Completed|\Throwable
    {
        $graceOver = $this->scheduler->now() >= ($shield->deadlineAt ?? PHP_INT_MAX);
        if ($completion instanceof Completed) {
            return $graceOver ? new CancelSignal(CancelCause::Grace) : $completion;
        }

        return $thrown ?? new CancelSignal(CancelCause::Grace);
    }

    /**
     * A shield node under this context whose only deadline is `$deadlineAt`, exactly: no
     * deadline above it caps it, and its expiry reads as `Deadline`. The cancel walk stops at
     * it, as at the node {@see shielded} creates; it keeps its parent link for the subtree
     * readings ({@see diagnostics}).
     *
     * @internal
     */
    public function shieldUntil(int $deadlineAt): self
    {
        $shield = $this->derive($deadlineAt);
        $shield->shield = true;

        return $shield;
    }

    /** The deadline of the nearest shield at or above this node, or null outside every shield. */
    private function enclosingShieldDeadline(): ?int
    {
        for ($node = $this; $node !== null; $node = $node->parent) {
            if ($node->shield) {
                return $node->deadlineAt;
            }
        }

        return null;
    }

    /**
     * Track a bare scope node so it reaps (and fires its `onReap`) when this scope
     * reaps — the consumer-facing derivers (`child`/`withCarried`/`withDeadline`)
     * route through here; the framed children of `spawn`/`parallel`/`parallelProcess` do NOT (they reap
     * through `runFramed` with their own `Completion`).
     */
    private function adoptScope(self $node): self
    {
        $this->scopeChildren[] = $node;

        return $node;
    }

    /**
     * A concrete child on the same scheduler, inheriting this context's deadline
     * (internal, self-typed).
     */
    private function newChild(): self
    {
        $child = $this->derive($this->deadlineAt);
        $child->graceBound = $this->graceBound;

        return $child;
    }

    /**
     * A node under this context with `$deadlineAt` as its deadline. The declared apps and the
     * derivation hook are COPIED into every node, never referenced through the parent: that is
     * what makes them immutable down the chain — a node holds its own copy and has no way to
     * add an app it did not inherit. The teardown-fault sink is copied the same way, so a deep
     * node's throwing `onReap` reaches the tree's one shared sink.
     */
    private function derive(?int $deadlineAt): self
    {
        return new self(
            $this->scheduler,
            $this,
            $deadlineAt,
            $this->onScopeDerived,
            $this->onTeardownFault,
            $this->apps,
        );
    }

    public function cancel(): void
    {
        $this->cancelWith(CancelCause::Explicit);
    }

    public function interrupt(): void
    {
        $this->cancelWith(CancelCause::Interrupt);
    }

    /** Cancel this context with a known cause (internal — `parallel` uses SiblingFault). */
    public function cancelWith(CancelCause $cause): void
    {
        if ($this->cancelled) {
            return;
        }
        if (
            $cause === CancelCause::Explicit
            && $this->deadlineAt !== null
            && $this->scheduler->now() >= $this->deadlineAt
        ) {
            $cause = $this->graceBound ? CancelCause::Grace : CancelCause::Deadline;
        }
        $this->cancelled = true;
        $this->cancelCause = $cause;
    }

    public function cancelled(): bool
    {
        if ($this->cancelled) {
            return true;
        }
        if ($this->deadlineAt !== null && $this->scheduler->now() >= $this->deadlineAt) {
            return true;
        }
        if ($this->shield) {
            return false;
        }

        return $this->parent?->cancelled() ?? false;
    }

    public function checkpoint(): void
    {
        $cause = $this->effectiveCancelCause();
        if ($cause !== null) {
            throw new CancelSignal($cause);
        }
    }

    /**
     * WHY this context is cancelled, resolved from the nearest cancelled/deadlined
     * point in the chain. A direct cancel keeps its cause if the same context's deadline
     * later elapses. A deadline (own or inherited) reads as `Deadline`, or as `Grace`
     * when it is a shield's grace; an ancestor's explicit cancel reads as `ParentCancel`
     * for a descendant; a `SiblingFault` teardown keeps its cause down the subtree. The
     * walk stops at a shield, as {@see cancelled} does.
     */
    #[\Override]
    public function effectiveCancelCause(): ?CancelCause
    {
        if ($this->cancelled) {
            return $this->cancelCause ?? CancelCause::Explicit;
        }
        if ($this->deadlineAt !== null && $this->scheduler->now() >= $this->deadlineAt) {
            return $this->graceBound ? CancelCause::Grace : CancelCause::Deadline;
        }
        if ($this->shield) {
            return null;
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
     * Withdraw the latest registration of `$hook`. The reap loop walks the hook list by
     * index, so the list is left alone once reaping starts, and a removal keeps it packed.
     */
    public function forgetReap(callable $hook): void
    {
        if ($this->reaped) {
            return;
        }
        for ($i = count($this->reapHooks) - 1; $i >= 0; $i--) {
            if ($this->reapHooks[$i] === $hook) {
                array_splice($this->reapHooks, $i, 1);

                return;
            }
        }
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
     * inherits this scope's deadline, apps, and derivation hook) whose carried
     * slot is SET to `$value`, then fire the tree's `onScopeDerived(parent, child)`
     * hook so a derivation is observable. The child shadows this scope's carried
     * value for its own subtree only; this scope is untouched. The value stays
     * opaque — core never looks inside it.
     */
    public function withCarried(mixed $value): self
    {
        $child = $this->adoptScope($this->newChild());
        $child->carried = $value;
        $child->carriedSet = true;
        if ($this->onScopeDerived !== null) {
            ($this->onScopeDerived)($this, $child);
        }

        return $child;
    }

    /**
     * Derive a child scope-tree node carrying `$sink` as its progress sink — the OUTPUT
     * edge, dual to {@see withCarried}. It routes through {@see adoptScope}/{@see
     * newChild}, so the node is supervised and inherits this scope's deadline and
     * apps exactly as the carried/deadline derivers do; only the sink is set on it.
     * The whole subtree spawned under the returned scope resolves the SAME sink through
     * {@see progressSink} (parent-chain walk), so a deep descendant reports up with no
     * re-threading, and a nested `withProgress` shadows it for its own subtree only.
     * This scope is untouched. Unlike `withCarried`, it does NOT fire `onScopeDerived`:
     * that hook's contract is carried-VALUE derivation tracing (its consumers read
     * parent/child pairs as carried shadowing), and this is the orthogonal output axis
     * — the same reason `withDeadline` derives a node without firing it.
     *
     * @param Channel<Progress> $sink
     */
    public function withProgress(Channel $sink): ContextContract
    {
        $child = $this->adoptScope($this->newChild());
        $child->progress = $sink;

        return $child;
    }

    /**
     * Report one opaque update to the nearest inherited progress sink. Core STAMPS
     * provenance — `spl_object_id($this)` is THIS reporting scope, so a work never
     * constructs a `Progress` and cannot spoof `source`. Non-blocking by construction:
     * it {@see Channel::offer}s and IGNORES the result, so a full or closed sink DROPS
     * the update rather than park or fault the work (latest-state, not an audit log; an
     * observer must never alter what it observes). NO-OP when unobserved — the guard
     * returns before any `Progress` or `spl_object_id` cost.
     */
    public function report(mixed $body): void
    {
        $sink = $this->progressSink();
        if ($sink === null) {
            return;
        }
        $sink->offer(new Progress(spl_object_id($this), $body));
    }

    /**
     * True iff an inherited progress sink exists. `report()` is already no-op-cheap when
     * unobserved; this lets a work SKIP building an expensive `$body` when nobody reads.
     */
    public function observed(): bool
    {
        return $this->progressSink() !== null;
    }

    /**
     * Resolve the progress sink NEAREST-ANCESTOR-first: this scope's own when
     * `withProgress` set one, else the closest ancestor that did, else null. The output
     * dual of {@see carried} — same parent-chain walk, so the sink inherits down the
     * whole subtree and is shadowable by a derived subtree.
     *
     * @return ?Channel<Progress>
     */
    private function progressSink(): ?Channel
    {
        if ($this->progress !== null) {
            return $this->progress;
        }

        return $this->parent?->progressSink();
    }

    /** @return Channel<mixed> */
    public function channel(int $capacity): Channel
    {
        $channel = new namespace\Channel($this->scheduler, max(0, $capacity));
        $this->channels ??= new \WeakMap();
        $this->channels[$channel] = true;

        return $channel;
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
     * Run a `Runnable` in a REAL FRESH SIBLING PROCESS (a re-exec'd child with no
     * parent heap — CPU/fault isolation), inside the declared app named `$app`. The unit
     * is projected, a sibling is spawned by the `ripht_process_run` native, and the
     * parent hands the child everything it needs over the socket as a version-led init
     * frame: the app's name, its resolved boot path, that app's config slice and secret
     * keys, and the projected wires (the `Runnable` plus the named crossed overrides).
     * The child loads the boot file once, builds the far env with the app's env closure,
     * rehydrates the `Runnable` through the app's `Registry` (gated), runs it, and
     * projects its `Completion` back — read here, decoded, and returned. The calling
     * fiber PARKS on the socket via the fd reactor, so every other fiber keeps running
     * while the sibling works.
     *
     * Nothing is fork-inherited: a fresh spawn has no parent heap, so the far environment
     * is rebuilt from the app's boot file, and the only per-call data that crosses is the
     * NAMED `$cross` overrides. An `$app` the Runtime did not declare is a PARENT-SIDE
     * `Refused('', 'unknown_app')`, checked first; a `$cross` value that declares
     * `crossesFork() === false` is a parent-side fast-refuse too (no process spawned); an
     * unlisted `Runnable`/crossed class is a CHILD-SIDE `Refused` (its allowlist is the
     * registry the app's boot file builds).
     *
     * @param list<Projectable> $cross
     */
    public function runProcess(Runnable $work, array $cross = [], string $app = Apps::MAIN): Completion|Refused
    {
        $entry = $this->apps?->get($app);
        if ($entry === null) {
            return new Refused('', 'unknown_app');
        }

        /**
         * PARENT-SIDE fast-refuse: a named override that declares it does not cross a
         * fork is refused BEFORE any process is spawned (no wasted sibling). The
         * Registry allowlist for both the overrides and the `Runnable` is enforced
         * CHILD-SIDE, where the app's registry is authoritative.
         */
        foreach ($cross as $item) {
            if ($item instanceof ScopeCarrier && !$item->crossesFork()) {
                return new Refused($item::class, 'does_not_cross_fork');
            }
        }

        $scheduler = $this->scheduler;
        $workWire = Wire::project($work);
        $crossWires = array_map(static fn (Projectable $item): array => Wire::project($item), $cross);

        /**
         * DETERMINISTIC in-process crossing: instead of spawning an OS sibling, run the
         * byte-identical logical crossing on THIS scheduler as a coroutine (see
         * {@see crossInProcess}). The non-deterministic path below spawns a real fresh
         * process.
         */
        if ($scheduler->isDeterministic()) {
            return $this->crossInProcess($app, $entry, $workWire, $crossWires);
        }

        $started = $scheduler->now();

        $forking = new Forking();

        try {
            $spawn = $forking->run();
        } catch (ReactorFault $fault) {
            return new HostFault('spawn_failed: ' . $fault->getMessage(), $workWire['id'], $started, $scheduler->now());
        }
        $handle = $spawn['handle'];
        $pid = $spawn['pid'];

        $initBody = ProcessCodec::encodeInit($app, $entry, $workWire, $crossWires);

        try {
            /** Write the init frame, then park on the same handle for the reply frame. */
            Frame::write($scheduler, $handle, $initBody);
            $reply = Frame::read($scheduler, $handle);
        } catch (\Throwable $error) {
            /**
             * A deadline/cancel (or any reactor fault) released the park before the
             * child replied: kill it, reap it, and close the handle before the throw
             * unwinds — no leaked fd, no zombie, no child left running.
             */
            try {
                $forking->kill($pid);
                $forking->reap($pid);
            } finally {
                $scheduler->closeHandle($handle);
            }

            throw $error;
        }
        $scheduler->closeHandle($handle);
        $forking->reap($pid);

        if ($reply === null) {
            /** Socket EOF without a complete frame: the child died before replying. */
            return new HostFault('child_no_reply', $workWire['id'], $started, $scheduler->now());
        }

        return ProcessCodec::decodeReply($reply, $workWire['id'], $started, $scheduler->now());
    }

    /**
     * The DETERMINISTIC in-process crossing: instead of spawning an OS sibling, project →
     * frame-encode → decode → {@see ForkCore::produce} on THIS context as a coroutine.
     * It exercises the FULL logical crossing — the `[u32-BE len][body]` framing and
     * canonical JSON, the boot-file load, the operation-fingerprint verify, the Registry
     * allowlist, the app-built far env, and the run — with only the OS spawn and fd inheritance
     * skipped, so a deterministic test reproduces the real crossing without a
     * spawned process. A forged fingerprint or an unlisted class refuses here
     * exactly as it would in a spawned child, because the same `ForkCore` verifies both.
     *
     * The codec round-trip is deliberate: encoding then decoding in memory drives the
     * exact framing and canonical-JSON path the spawn takes, where a NaN, a `"1"`-vs-`1`,
     * a float, or a key-order bug would otherwise hide behind a live object reference.
     * The reply crosses through the same codec as a real child: the settled
     * `Completion|Refused` is encoded with the child's own {@see ProcessCodec} functions
     * and decoded with {@see ProcessCodec::decodeReply}, so a backed enum case returns as
     * its value, a `JsonSerializable` as its serialized form, and a value JSON cannot
     * carry as `HostFault('return_not_wire_safe')`, exactly as from a spawned child. The
     * reply's identity and timing come from this side, as they do for a real child.
     *
     * The far unit runs with an empty fiber-local record, as a spawned child starts with
     * none: nothing bound by the caller crosses. The boot file is loaded through the same
     * per-process {@see BootFile} cache, so each app is evaluated once per process here
     * too, exactly as in a spawned child. The far unit therefore shares this process's
     * static state: this path proves the wiring, and isolation is proven only by a real
     * crossing.
     *
     * @param Projected $workWire
     * @param list<Projected> $crossWires
     */
    private function crossInProcess(string $app, AppEntry $entry, array $workWire, array $crossWires): Completion|Refused
    {
        $initBody = ProcessCodec::encodeInit($app, $entry, $workWire, $crossWires);

        $framed = Frame::encode($initBody);
        /** @var array{1: int} $header */
        $header = unpack('N', substr($framed, 0, 4));
        /** @var Init $init */
        $init = json_decode(substr($framed, 4, $header[1]), true, 512, JSON_THROW_ON_ERROR);

        $started = $this->scheduler->now();
        $result = $this->scheduler->isolated(fn (): Completion|Refused => ForkCore::produce($init, $this));
        $reply = $result instanceof Refused
            ? ProcessCodec::encodeRefused($result->class, $result->reason)
            : ProcessCodec::encodeCompletion($result);

        return ProcessCodec::decodeReply($reply, $workWire['id'], $started, $this->scheduler->now());
    }

    /**
     * Run several `Runnable`s cross-process CONCURRENTLY — each work in its own framed
     * child of a nursery under this context, one fiber per work. Every fiber parks on its
     * child's reply, so the siblings run in parallel; a done-counter resumes the calling
     * fiber once the last slot settles. The same `$cross` overrides are handed to every
     * child, and every work crosses into the same declared app, `$app`.
     *
     * `$maxInFlight` (> 0) bounds how many works are in flight at once, as in `parallel`:
     * the first `min($maxInFlight, count($works))` launch at entry and each finishing work
     * launches the next before it counts itself done. Null or ≤ 0 launches every work at
     * once. Every launched work inherits the caller's fiber-local record, read once here.
     *
     * Each work's frame is bound to its own context, so this context's deadline or
     * cancel releases its park: the forked child is killed and reaped, and the slot
     * settles `Cancelled`; a work still waiting for a slot never forks and settles
     * `Cancelled` as well. Results are positional and FLAT, one per work:
     *   - the frame completed    -> the raw `runProcess` return (its `Completion` or `Refused`)
     *   - the frame did not      -> the frame's own `Cancelled` / `Threw` / `HostFault`
     * A job that fails inside its child is a returned `Completion`, so it cancels
     * nothing. A parent-side defect in a slot (a projection throw → `Threw`, or a
     * `HostFault`) cancels the live and waiting siblings as `Cancelled(SiblingFault)`, as
     * `parallel` does. Like `parallel`, it throws `LogicException` outside a scheduled
     * fiber: with no caller to park, nothing would ever fill the results.
     *
     * @param list<Runnable> $works
     * @param list<Projectable> $cross
     * @return list<Completion|Refused>
     */
    public function parallelProcess(array $works, array $cross = [], ?int $maxInFlight = null, string $app = Apps::MAIN): array
    {
        $total = count($works);
        if ($total === 0) {
            return [];
        }

        /** @var list<Completion|Refused|null> $results */
        $results = array_fill(0, $total, null);
        $limit = ($maxInFlight !== null && $maxInFlight > 0) ? min($maxInFlight, $total) : $total;
        $next = 0;
        $done = 0;
        $parent = \Fiber::getCurrent()
            ?? throw new \LogicException('Context::parallelProcess must run inside a scheduled fiber');
        $nursery = $this->newChild();
        /**
         * Read once: a refill launches from inside the sibling that just finished, whose
         * fiber-local record is not the caller's.
         */
        $inherit = Scheduler::currentBindings();

        $launch = function () use (&$launch, &$next, &$done, &$results, $total, $works, $cross, $app, $nursery, $parent, $inherit): void {
            $index = $next;
            $next++;
            $child = $nursery->newChild();
            $work = $works[$index];
            $fiber = $this->scheduler->fiber(function () use ($work, $cross, $app, $child, $index, &$results, &$done, &$next, $total, $parent, $nursery, &$launch): void {
                $completion = $this->runFramed(
                    static fn (self $framed): Completion|Refused => $framed->runProcess($work, $cross, $app),
                    $child,
                );
                $settled = $completion instanceof Completed ? $completion->value : null;
                $results[$index] = $settled instanceof Completion || $settled instanceof Refused ? $settled : $completion;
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
            }, $inherit);
            $this->scheduler->enqueue($fiber);
        };

        for ($i = 0; $i < $limit; $i++) {
            $launch();
        }
        \Fiber::suspend();
        $launch = null;

        /**
         * Every slot is filled by the time the last child resumes us above.
         *
         * @var list<Completion|Refused> $results
         */
        return $results;
    }

    public function diagnostics(): Diagnostics
    {
        return new Diagnostics(
            $this->scheduler->liveBindingsUnder($this),
            $this->wakes + $this->scheduler->pendingWakesUnder($this),
        );
    }

    /**
     * Whether `$node` is this context or one of its descendants. The run's root
     * ({@see Scheduler::root}) encloses every node, an unbound fiber's null included.
     *
     * @internal
     */
    public function encloses(?self $node): bool
    {
        if ($this->scheduler->root() === $this) {
            return true;
        }
        for (; $node !== null; $node = $node->parent) {
            if ($node === $this) {
                return true;
            }
        }

        return false;
    }

    /**
     * Add the wakes of an ended binding to this context and every ancestor, so a subtree's
     * settled count is one field.
     *
     * @internal
     */
    public function absorbWakes(int $count): void
    {
        for ($node = $this; $node !== null; $node = $node->parent) {
            $node->wakes += $count;
        }
    }

    public function awaitCancel(): never
    {
        $this->scheduler->parkHold($this);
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
     *
     * @param-immediately-invoked-callable $work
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
            $child->cancelWith($signal->cause);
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
                Threw::framesFrom($defect),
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
        if ($this->reaped) {
            return;
        }
        $this->reaped = true;

        /**
         * Cascade to the bare scope children FIRST, LIFO: each exits with this scope,
         * so its teardown runs before this scope's own. A bare node carries no single
         * value — it settles `Completed(null)` on a clean drain, or `Cancelled` when
         * the tree was cancelled (deadline / explicit / ancestor), read from the node
         * itself so a cancelled subtree's teardown sees the cause.
         */
        for ($i = count($this->scopeChildren) - 1; $i >= 0; $i--) {
            $scope = $this->scopeChildren[$i];
            $now = $this->scheduler->now();
            $scope->reap(
                $scope->cancelled()
                    ? new Cancelled($scope->effectiveCancelCause() ?? CancelCause::Explicit, null, null, $now, $now)
                    : new Completed(null, null, $now, $now),
            );
        }
        $this->scopeChildren = [];

        for ($i = count($this->reapHooks) - 1; $i >= 0; $i--) {
            try {
                ($this->reapHooks[$i])($completion);
            } catch (\Throwable $fault) {
                /**
                 * Record-don't-drop: teardown must attempt and complete EVERY remaining
                 * hook, so a throwing hook is never rethrown — but its fault is handed to
                 * the Runtime-level `onTeardownFault` sink instead of being lost. The live
                 * throwable is projected to a {@see FaultSnapshot} BEFORE the sink sees it:
                 * a recorded value, not a live `\Throwable`, so `getTrace()`'s argument
                 * values (the ones the crossing drops) can't leak through a diagnostic that
                 * logs or stores it. The scope is passed as its `spl_object_id` — an int
                 * discriminator to correlate faults, NOT the live scope: this scope is
                 * mid-teardown and half-torn-down, so handing it out would let the sink act
                 * on a destroying object. Null sink = the original silent-swallow behavior.
                 */
                if ($this->onTeardownFault !== null) {
                    try {
                        ($this->onTeardownFault)(spl_object_id($this), FaultSnapshot::fromThrowable($fault), $completion);
                    } catch (\Throwable) {
                        /**
                         * A throw from `onTeardownFault` is swallowed — the ONE acceptable
                         * drop, because completing teardown outranks reporting a bug in the
                         * reporter, and there is no third level to escalate to. Recursing
                         * into the sink again would be infinite regress, and we are already
                         * in degraded teardown handling another hook's fault.
                         */
                    }
                }
            }
        }
        $this->reapHooks = [];

        /**
         * After the hooks, which may still flush through a channel. A close resumes each parked
         * peer through the scheduler's ready queue, so it is safe outside a fiber too.
         */
        if ($this->channels !== null) {
            foreach ($this->channels as $channel => $_) {
                $channel->close();
            }
            $this->channels = null;
        }
    }

    /**
     * Close the root scope after the scheduler has drained every fiber: reap it (so
     * its own `onReap` fires) and cascade to its bare scope-tree descendants. The
     * root is not run-framed, so `Runtime::run` calls this once the loop returns —
     * the structured close of the WHOLE tree. `Completed(null)` on a clean run, or
     * `Cancelled` if the root was cancelled.
     */
    public function reapAsRoot(): void
    {
        $now = $this->scheduler->now();
        $this->reap(
            $this->cancelled()
                ? new Cancelled($this->effectiveCancelCause() ?? CancelCause::Explicit, null, null, $now, $now)
                : new Completed(null, null, $now, $now),
        );
    }
}
