<?php

declare(strict_types=1);

namespace Ripht\Contract;

use Ripht\Apps;
use Ripht\Channel\SelectResult;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Refused;
use Ripht\Progress;
use Ripht\Runtime\Diagnostics;

/**
 * The supervision context AND the nursery — the surface a consumer builds on.
 *
 * Authority-by-parameter: taking a `Context` IS the grant to spawn. No async/await
 * — `spawn` fires concurrent work the scheduler runs; `parallel` waits by
 * suspending the caller (straight-line, no keyword). Structured by construction:
 * a context's close awaits/cancels every child it spawned (no orphan fibers).
 * Cancellation is a value delivered as an event; deadlines only tighten; `onReap`
 * teardown is LIFO, un-skippable, and sees the raw completion. A scope carries one
 * opaque, consumer-typed value, resolved nearest-ancestor-first and shadowable by a
 * derived subtree (`carried`/`withCarried`); core never inspects it.
 */
interface Context
{
    /**
     * Fire a fiber bound to THIS context (it cannot outlive the context). No await.
     * The work is INVOKED WITH ITS CHILD CONTEXT: `$work($childContext)` —
     * authority-by-parameter holds at the spawn boundary (the work receives the
     * grant, never closes over it).
     *
     * @param callable(Context $child): mixed $work
     */
    public function spawn(callable $work): void;

    /**
     * Run works concurrently and return their raw completions positionally — a work's
     * failure never throws, cancelled backfilled. Optional bounded concurrency (max in
     * flight). Throws `LogicException` outside a scheduled fiber (a misuse, not an outcome).
     * Each work is invoked as `$work($childContext)`, same as `spawn`.
     *
     * @param list<callable(Context $child): mixed> $works
     * @return list<Completion>
     */
    public function parallel(array $works, ?int $maxInFlight = null): array;

    /** A child context; its close reaps the whole subtree. */
    public function child(): Context;

    /** Narrow the deadline (min of existing and new); never extends. Seconds from now. */
    public function withDeadline(float $seconds): Context;

    /** Request cancellation (cooperative + forced); observed as a value at conclusion. */
    public function cancel(): void;

    /**
     * Cancel this context as a user interrupt: cause `Interrupt`, the cause SIGINT delivers.
     * Fibers parked under it release with a `CancelSignal(Interrupt)`; one that leaves `run()`
     * uncaught ends the process with status 130 and no output, as SIGINT does.
     */
    public function interrupt(): void;

    /** Is this context (or an ancestor) cancelled? */
    public function cancelled(): bool;

    /**
     * The effective cancellation cause at this context, or `null` while it is not cancelled.
     * A direct cancel keeps its cause if the same context's deadline later elapses. An elapsed
     * deadline is `Deadline` (or `Grace` under a shield); an ancestor's explicit cancel is
     * `ParentCancel`; a shield stops the ancestor walk.
     */
    public function effectiveCancelCause(): ?CancelCause;

    /**
     * A cooperative cancellation point for work that never parks (a CPU loop, a long parse):
     * when this context (or an ancestor) is cancelled, throw the same `CancelSignal` a park
     * would deliver, carrying the exact cause (`Deadline`, `Explicit`, `ParentCancel`,
     * `Interrupt`, `Terminate`, `SiblingFault`, or `Grace` under a shield). Otherwise return at once.
     *
     * @throws \Ripht\Runtime\CancelSignal
     */
    public function checkpoint(): void;

    /**
     * Hold the calling fiber until this context is cancelled, and end by throwing the
     * `CancelSignal` that cancel carries. An explicit park for a daemon with nothing to
     * await (a background worker with no work, a server between requests): the only things
     * that end it are a cancel of this context or an ancestor, a deadline on either, and a
     * signal frame from the live signal watch (which cancels the root). It never ends on a
     * timer and never wakes to check: with nothing else due, the loop blocks in the reactor
     * with no bound. A context already cancelled throws at once without parking.
     *
     * Where nothing can end the hold (no live signal watch on the real clock, no other
     * fiber that could cancel, no deadline), the fiber settles `HostFault('hold_unwakeable')`
     * rather than waiting forever; the deadlock rule for a plain channel wait is unchanged.
     * Throws `LogicException` outside a scheduled fiber.
     *
     * @throws \Ripht\Runtime\CancelSignal
     */
    public function awaitCancel(): never;

    /**
     * Run `$work` to completion even when this context is cancelled, bounded by `$grace`
     * seconds alone: a teardown that must finish (a flush, a rollback, a goodbye frame)
     * from a unit that is already cancelled, or from its `onReap` hook.
     *
     * `$work` runs as a framed child under a shield node that keeps its parent link, so
     * `carried()`, the declared apps and the tree's hooks resolve as for any child, but no
     * cancel or deadline above the shield reaches it or anything spawned under it. Its
     * deadline is `$grace` from now, capped by an enclosing shield's. When the grace runs
     * out the whole subtree is cancelled with `CancelCause::Grace` and this throws
     * `CancelSignal(Grace)`, also when the work returned and the grace ran out while its
     * children were awaited; otherwise it returns the work's value, or rethrows what the
     * work threw, once every child the work spawned has finished. The calling fiber parks
     * meanwhile, and nothing but the work's end releases it. Call it from a fiber running
     * under this context or a descendant: this context's reap does not wait for the shield.
     *
     * @template R
     *
     * @param callable(Context): R $work
     * @return R
     *
     * @throws \Ripht\Runtime\CancelSignal when the grace runs out
     * @throws \Ripht\Runtime\ClockRefused when `$grace` is not a positive, finite duration of at least 1 ns
     * @throws \Ripht\Local\Unbound outside a fiber the Ripht scheduler runs (before or after `run`,
     *         in a user-created `\Fiber`, in the root's teardown)
     */
    public function shielded(callable $work, float $grace): mixed;

    /**
     * A snapshot of this context's subtree (this context and every context derived from it):
     * the fiber-local records its live fibers hold, walked at read time, and how many times a
     * fiber bound in it resumed from a park. The root's `liveBindings` counts every live
     * record in the run. For tests and diagnostics, not a metrics API.
     */
    public function diagnostics(): Diagnostics;

    /** Seconds until the tightest deadline, or INF. */
    public function remaining(): float;

    /** Register LIFO teardown; the hook receives the raw Completion. */
    public function onReap(callable $hook): void;

    /**
     * Withdraw the most recently registered `onReap` hook identical (`===`) to `$hook`, so a
     * resource closed before its scope ends is not kept reachable by that scope. Does nothing
     * when no such hook is registered, or once the scope has started reaping.
     */
    public function forgetReap(callable $hook): void;

    /**
     * The opaque value carried on this scope, resolved NEAREST-ANCESTOR-first: this
     * scope's own value when it set one, otherwise the closest ancestor that did, or
     * `null` when nothing on the chain carries anything. Core returns it untouched —
     * it never inspects, keys, or types the payload. A consumer binds its typed
     * dependencies from this value at DISPATCH (through its own factory) and never
     * reads it inside a unit body.
     */
    public function carried(): mixed;

    /**
     * Derive a real child scope (supervised, inheriting deadline and registry) whose
     * carried slot is SET to `$value`, and fire the tree's `onScopeDerived` hook so
     * the derivation is observable. The child shadows this scope's carried value for
     * its own subtree only; this scope is untouched. The value stays opaque.
     */
    public function withCarried(mixed $value): Context;

    /**
     * Derive a real child scope carrying `$sink` as its progress sink — the OUTPUT
     * edge, dual to `withCarried`'s input edge. Everything spawned under the returned
     * scope, at ANY depth, reports UP to the same `$sink` with NO channel re-threading
     * through intermediate call signatures (resolved nearest-ancestor-first, exactly
     * like `carried()`; a nested `withProgress` shadows it for its own subtree). This
     * scope is untouched. Opt-in: a scope with no `withProgress` in its ancestry is
     * UNOBSERVED, and `report()` on it is a no-op.
     *
     * @param Channel<Progress> $sink the fan-in channel the consumer reads while the
     *        work runs; a full sink DROPS the newest update rather than block the work
     *        (latest-state semantics — size it and drain it promptly; see `report()`)
     */
    public function withProgress(Channel $sink): Context;

    /**
     * Report ONE opaque progress update to the nearest inherited progress sink. Core
     * STAMPS provenance — it builds `new Progress(spl_object_id($this), $body)` and
     * `offer()`s it — so a work supplies only a `body` and never constructs a
     * `Progress`, never touches the raw channel, and cannot spoof `source` or receive
     * another work's updates (the shared sink is write-only from the work's side).
     *
     * report() NEVER BLOCKS THE WORK: it is a non-blocking try-send that DROPS the
     * update when the sink is full or closed (a stalled or vanished consumer — TUI
     * closed, reader errored — never stalls the observed work). Turning on observation
     * must not alter or halt what is observed. Progress is latest-state, not an audit
     * log: a slow reader wants the newest update, so an intermediate drop is correct;
     * every-update durability is a different primitive. NO-OP when this scope is
     * unobserved (no inherited sink) — the zero-cost-when-unobserved property that keeps
     * this a single opt-in channel, not a hook zoo.
     *
     * This is coroutine-scoped: a live `Channel` cannot cross a worker process, so
     * only a work in this process reports upward.
     */
    public function report(mixed $body): void;

    /**
     * True iff an inherited progress sink exists. `report()` is already no-op-cheap
     * when unobserved, but building an expensive `$body` is not — so a work guards the
     * construction: `if ($c->observed()) { $c->report($costlyUpdate); }`.
     */
    public function observed(): bool;

    /**
     * Create a bounded channel owned by this context. A channel belongs to the context
     * that made it and is closed when that context ends; a fiber parked on it is released
     * by that close or by its own context's cancel. The close runs after this context's
     * `onReap` hooks. Make it on the scope that should own its lifetime (a connection's
     * channel on the connection scope, an SSE stream's on the request scope).
     *
     * @return Channel<mixed>
     */
    public function channel(int $capacity): Channel;

    /**
     * Await the FIRST ready channel among `$channels` (streaming fan-in: many
     * streams, a server across connections, worker result channels). Returns which
     * channel is ready + its value; cancellation-aware (this context's cancel
     * releases the wait).
     *
     * @param Channel<mixed> ...$channels
     */
    public function select(Channel ...$channels): SelectResult;

    /**
     * Execute a `Runnable` in a REAL FRESH SIBLING PROCESS (a re-exec'd child with no
     * parent heap — CPU/fault isolation), inside the declared app named `$app`: project
     * it, spawn the sibling, and far-side the child loads that app's boot file (once per
     * process), builds the far env from a `Boot` and the crossed overrides, rehydrates
     * the `Runnable` through the app's `Registry` (gated, allowlist-before-instantiate),
     * runs it under a scope carrying that env, and projects its `Completion` back.
     * Returns the `Completion` (so the consumer classifies it exactly like an in-process
     * one), or `Refused` — either PARENT-SIDE (an `$app` the Runtime did not declare is
     * `unknown_app`; a named `$cross` value whose `crossesFork()` is false is
     * `does_not_cross_fork`; no process is spawned) or CHILD-SIDE (a boot file refusal, or
     * a `Runnable`/crossed class the app's `Registry` does not allow). The calling fiber
     * parks until the sibling finishes; cancellation-aware (the deadline kills + reaps
     * it).
     *
     * Nothing crosses implicitly. `$cross` NAMES the projected overrides the app's env
     * closure receives; each must be a `Projectable` the app's `Registry` allows, and —
     * when it implements `ScopeCarrier` — declare `crossesFork() === true`. Everything
     * else the child needs comes from the app's boot file, its config slice, or is
     * derived locally (`Boot`).
     *
     * @param list<Projectable> $cross
     */
    public function runProcess(Runnable $work, array $cross = [], string $app = Apps::MAIN): Completion|Refused;

    /**
     * Run several `Runnable`s cross-process CONCURRENTLY — one `runProcess` per
     * work, the calling fiber parked until the last child replies. Results are positional and FLAT: each element is the raw
     * `runProcess` return for that work (`Completion|Refused`), with no
     * `parallel`-style `Completed` wrapping — so `$results[$i]->ok` and
     * `$results[$i]->value` read the outcome directly. `$cross` names the projected
     * overrides every child receives and `$app` the declared app every child runs in,
     * exactly as `runProcess` documents. `$maxInFlight`
     * (> 0) bounds how many children run at once, as in `parallel`: each finishing work
     * launches the next, and null or ≤ 0 launches every work at once. Throws
     * `LogicException` outside a scheduled fiber, exactly like `parallel`.
     *
     * @param list<Runnable> $works
     * @param list<Projectable> $cross
     * @return list<Completion|Refused>
     */
    public function parallelProcess(array $works, array $cross = [], ?int $maxInFlight = null, string $app = Apps::MAIN): array;
}
