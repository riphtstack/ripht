<?php

declare(strict_types=1);

namespace Ripht\Contract;

use Ripht\Channel\SelectResult;
use Ripht\Outcome\Refused;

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
     * Run works concurrently and return their raw completions positionally — never
     * throws, cancelled backfilled. Optional bounded concurrency (max in flight).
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

    /** Is this context (or an ancestor) cancelled? */
    public function cancelled(): bool;

    /** Seconds until the tightest deadline, or INF. */
    public function remaining(): float;

    /** Register LIFO teardown; the hook receives the raw Completion. */
    public function onReap(callable $hook): void;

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
     * Create a bounded channel GOVERNED by this context — cancelling the context
     * releases every fiber parked on send/receive (the cancellation-awareness has
     * a defined owner: bind a connection's channel to the connection scope, an SSE
     * stream's to the request scope).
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
     * parent heap — CPU/fault isolation): project it, spawn the sibling, and far-side
     * the child re-locates the app's `Comproot` by class-string, rebuilds the base
     * `Env` from `ReproducingFacts`, rehydrates the `Runnable` through the tier's
     * `Registry` (gated, allowlist-before-instantiate), runs it under a scope carrying
     * that `Env`, and projects its `Completion` back. Returns the `Completion` (so the
     * consumer classifies it exactly like an in-process one), or `Refused` — either a
     * PARENT-SIDE fast-refuse of a named `$cross` value that is not `Projectable` or
     * whose `crossesFork()` is false (no process spawned), or a CHILD-SIDE refusal of a
     * `Runnable`/crossed class the far `Registry` does not allow. The calling fiber
     * parks until the sibling finishes; cancellation-aware (the deadline kills + reaps
     * it). Compose N across processes by `parallel([fn($c) => $c->runProcess($a), ...])`.
     *
     * Nothing crosses implicitly. `$cross` NAMES the projected overrides the child's
     * `Comproot` merges onto the base `Env`; each must be a `Projectable` the
     * `Registry` allows, and — when it implements `ScopeCarrier` — declare
     * `crossesFork() === true`. Everything else the child needs is re-locatable (the
     * `Comproot` class-string) or derived locally (`ReproducingFacts`). A closure
     * cannot cross a fresh spawn, which is why the far environment is a re-located
     * `Comproot`, not a fork-inherited bootstrap.
     *
     * @param list<Projectable> $cross
     */
    public function runProcess(Runnable $work, array $cross = []): Completion|Refused;

    /**
     * Run several `Runnable`s cross-process CONCURRENTLY — one `runProcess` per
     * work, all in flight at once, the calling fiber parked until the last child
     * replies. Results are positional and FLAT: each element is the raw
     * `runProcess` return for that work (`Completion|Refused`), with no
     * `parallel`-style `Completed` wrapping — so `$results[$i]->ok` and
     * `$results[$i]->value` read the outcome directly. `$cross` names the projected
     * overrides every child merges, exactly as `runProcess` documents.
     *
     * @param list<Runnable> $works
     * @param list<Projectable> $cross
     * @return list<Completion|Refused>
     */
    public function parallelProcess(array $works, array $cross = []): array;
}
