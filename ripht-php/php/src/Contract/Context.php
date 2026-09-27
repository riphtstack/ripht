<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * The supervision context AND the nursery — the surface a consumer builds on.
 *
 * Authority-by-parameter: taking a `Context` IS the grant to spawn. No async/await
 * — `spawn` fires concurrent work the scheduler runs; `parallel` waits by
 * suspending the caller (straight-line, no keyword). Structured by construction:
 * a context's close awaits/cancels every child it spawned (no orphan fibers).
 * Cancellation is a value delivered as an event; deadlines only tighten; `onReap`
 * teardown is LIFO, un-skippable, and sees the raw completion. Capability carry is
 * hierarchical (subtree-scoped).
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

    /** Pin a capability to this context's lifetime (subtree-scoped; children inherit/override). */
    public function provide(object $value): Context;

    /** Resolve an OPTIONAL capability provided here or on an ancestor, or null. */
    public function get(string $class): ?object;

    /** True if the capability is resolvable here or on an ancestor. */
    public function has(string $class): bool;

    /**
     * Resolve a REQUIRED capability, or throw `CapabilityMissing` (a diagnosable
     * config fault) — never a silent null-deref inside a verb.
     *
     * @template T of object
     * @param class-string<T> $class
     * @return T
     */
    public function need(string $class): object;

    /**
     * Root-PFA-bind: return `$verb` with the named capabilities pre-resolved from
     * this context, so callers invoke it with zero `get()` and no locator.
     *
     * @param list<class-string> $capabilities
     */
    public function bindVerb(callable $verb, array $capabilities): callable;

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
     * Execute a `Runnable` in a SEPARATE PROCESS (real fork — CPU/fault isolation):
     * project it, cross the boundary, rehydrate far-side through the tier's
     * `Registry` (gated), invoke it with a far-side context, and project its
     * `Completion` back. Returns the `Completion` (so the consumer classifies it
     * exactly like an in-process one), or `Refused` when the far tier did not
     * declare/grant it (the command was never run). The calling fiber parks until
     * the process finishes; cancellation-aware (the deadline aborts it). Compose N
     * across processes by `parallel([fn($c) => $c->runProcess($a), ...])`.
     * (A durable pre-forked WorkerPool is a reserved optimization over this.)
     *
     * The far-side context is FRESH (it does not inherit the parent's live
     * capabilities — a forked handle would corrupt). `$bootstrap(Context $far): void`
     * runs in the child on that fresh root BEFORE the Runnable and provides freshly
     * REBUILT capabilities, so a Runnable can `need()` them far-side. It is
     * fork-inherited, so it must build fresh instances, never close over a live
     * parent handle — the composition root, re-run in the child.
     *
     * @param (callable(Context): void)|null $bootstrap
     */
    public function runProcess(Runnable $work, ?callable $bootstrap = null): Completion|Refused;

    /**
     * Run several `Runnable`s cross-process CONCURRENTLY — one `runProcess` per
     * work, all in flight at once, the calling fiber parked until the last child
     * replies. Results are positional and FLAT: each element is the raw
     * `runProcess` return for that work (`Completion|Refused`), with no
     * `parallel`-style `Completed` wrapping — so `$results[$i]->ok` and
     * `$results[$i]->value` read the outcome directly. `$bootstrap` runs fresh in
     * every child exactly as `runProcess` documents it.
     *
     * @param list<Runnable> $works
     * @param (callable(Context): void)|null $bootstrap
     * @return list<Completion|Refused>
     */
    public function parallelProcess(array $works, ?callable $bootstrap = null): array;
}
