# ripht-php SURFACE contract — v1.6 (ratified 2026-09-27, both sides; later changes ratified by both)

> v1.6 (2026-09-27): `Completion` gains a PROPERTY introspection surface (owner-directed) — a
> `CompletionStatus` enum (`$status` for `match`), boolean hooks `$ok/$failed/$cancelled/$threw/$hostFaulted`
> derived from `$status`, `$durationNs`, and value-extraction methods `value()`/`valueOr()`; the marks
> (`$identity/$startedNs/$endedNs`) are now read as PROPERTIES (the pass-through methods are gone). Added
> `Context::parallelProcess` (flat `list<Completion|Refused>`, no wrapping — kills the `->value->value`
> double-unwrap). `Net::connect` is now non-blocking + deadline-cancellable. `Io` gains
> `writeAll`/`readAll`/`readExactly`; `Clock` gains `now`/`elapsedNs`/`elapsed`; `Io::accept` is RESERVED
> (needs a listener native). This MOVES the boundary consumer signed as "keep Completion raw" — owner
> authority; predicates read the CALL OUTCOME (mechanism), never the returned value (that stays policy).
> v1.5 (2026-09-27): `Channel`/`select` IMPLEMENTED (were stubs) — same-scheduler, no native; added
> `SendOnClosed extends ChannelClosed`; a deadlocked all-blocked cycle settles as `HostFault('deadlock')`.
> Cross-fork channels reserved. `Completion` unchanged.
> v1.4 (2026-09-27): `Context::runProcess` gained `?callable $bootstrap` — the child's root context is
> fresh (fd-safe: no inherited live capabilities), so a Runnable that needs capabilities gets them from a
> far-side bootstrap that rebuilds fresh instances (the composition root, re-run in the child). Without
> it only a pure-compute Runnable works across the fork. Raised by the framework session at C5.5.
> v1.3 (2026-09-27): `Registry::rehydrate` returns `object` (PHP forbids `object|<class>`; a `Refused` is
> an object — branch on `instanceof`). Pinned: a Projectable's ctor args must be wire-safe or
> `Wire::project` throws; Wire is non-recursive in v1. Gate order in `rehydrate` is allowlist-before-
> `class_exists` (an undeclared wire class never autoloads). Surfaced at C5 (return type) + framework
> session (wire-safe pin, gate order).
> v1.2 (2026-09-27): `Cpu::run` takes `int $workUnits` and returns `void` — dropped the `callable`
> overload. A PHP closure can't run off the carrier (non-ZTS); accepting one silently violated the
> "off the carrier" contract by running inline. Off-carrier PHP work is `Context::runProcess`. Raised by
> the framework session at C2, applied in `Ripht\Cpu`.
> v1.1 (2026-09-27): pinned `provide()` as mutate-in-place, and `get()` resolution as concrete-class key
> then `instanceof` (no pre-keyed interfaces) — closing an ambiguity the C1 impl surfaced. Signatures
> unchanged. Raised by the framework session, applied in `Runtime\Context`.

The ratified PHP seam between **ripht-php (mechanism)** and its **consumers** (a plain PHP app, Consumer,
any framework). This file IS the boundary: consumers code to it, ripht-php implements it, both sides
ratify any change. **v1.6 is proven end-to-end** — every interface here was exercised by a green stage
(C1–C10) and the example suite; see `STATUS.md` / `VERDICT.txt`. The machine-checkable form is `php/src/Contract/*`; this doc is the authority for
intent + the named decisions. All PHP is **PHPStan level `max`** (`php/phpstan.neon`), `declare(strict_types=1)`.

## The separation (non-negotiable)

ripht-php is **mechanism only** and framework-agnostic. It contains **NO** `Unit`, outcome model
(`T|Err|Cancelled|Fault`), `Frame`, finishes, modules, composition root, jev-class, or terse verbs —
those are the consumer's. The admission test for anything here: *"would a non-Consumer PHP app on Ripht
also need this?"* The mechanism **catches**; the consumer **classifies**.

## Layering

```
consumers  →  ripht-php SURFACE (this file)  →  ripht_* native contract (CONTRACT.md)
                depend on the PHP surface only; never call natives (§12.1)
```

## Execution: Runtime · Context (nursery + supervision + capability carry)

- `Runtime::run(callable(Context $root): mixed $main): mixed` — boot the scheduler, make the root
  Context, run `$main` as the root fiber, drive to completion. A deterministic construction (virtual
  time + controllable ordering) exists for reproducible tests.
- **Work-callable signature (pinned):** `spawn`/`parallel` invoke work as **`$work($childContext)`** —
  the child Context is PASSED (authority-by-parameter at the spawn boundary; work never closes over it).
- `Context`:
  - `spawn(callable(Context): mixed): void` — fire a fiber BOUND to this context (nursery). No await.
  - `parallel(list<callable(Context): mixed>, ?int $maxInFlight = null): list<Completion>` — concurrent,
    raw completions positional, cancelled backfilled, **never throws**; optional bounded concurrency.
  - `child(): Context` · `withDeadline(float): Context` (min-only) · `cancel()` · `cancelled(): bool` ·
    `remaining(): float`.
  - `onReap(callable): void` — LIFO, un-skippable, receives the raw `Completion`.
  - Capability carry (hierarchical, subtree-scoped): `provide(object): Context` ·
    `get(string): ?object` (optional) · `has(string): bool` (probe) · `need(string): object` (required,
    throws `CapabilityMissing`) · `bindVerb(callable, list<class-string>): callable` (root-PFA — a verb
    arrives pre-wired, zero `get()` in userland).
  - **`provide()` MUTATES the receiving context in place and returns it** (for chaining:
    `$root->provide($http)->provide($db)`). It does NOT fork an immutable context. Consequence, and a
    consumer contract: a capability scoped to an operation (per-request / per-turn) MUST be provided on a
    `child()`, NEVER on a longer-lived context (the root) — providing an operation-scoped value on the
    root leaks it to every operation.
  - **Resolution is by concrete class key, then by `instanceof`.** `provide($v)` stores `$v` only under
    `$v::class`. `get(T)` returns the exact-key match if present, else the first provided value that is
    `instanceof T`, else resolves up the parent chain. Interfaces and parents are matched at `get()`-time,
    never pre-keyed — so two capabilities that share an incidental interface can never overwrite each
    other. Resolving a role interface (`get(HttpClient::class)`) stays precise; resolving an accidental
    shared marker is simply not something any consumer does.
- **Structured concurrency by construction:** a context's close AWAITS/CANCELS every child it spawned.
  Orphan fibers are impossible; a context cannot report `Completed` while a child is live.

## Transparent primitives (no await — each `Fiber::suspend`s internally)

Static facades over the ambient scheduler; the caller writes straight-line code:

- `Io::read(int $handle, int $max = 65536): string` · `Io::write(int $handle, string $data): int` — the
  single low-level ops (one call under-delivers on a full/non-blocking buffer). The full-guarantee helpers:
  `Io::writeAll(int $handle, string $data): int` (writes EVERY byte, parking on writable for backpressure),
  `Io::readAll(int $handle): string` (to EOF), `Io::readExactly(int $handle, int $len): string` (exactly
  `$len` or throws on early EOF / negative length). `Io::accept(int $handle): int` is **RESERVED** — it
  throws; a server accept loop needs a listener native the `ripht_*` floor does not yet provide.
- `Cpu::run(int $workUnits): void` — offload CPU work (Rust-side work-units) OFF the carrier thread; the
  fiber parks until done (`ripht_offload_thread`). It takes work-UNITS, **never a PHP closure**: the
  engine is non-ZTS, so a closure cannot run off the carrier — accepting one and running it inline would
  silently freeze every fiber (the exact opposite of the contract). Off-carrier PHP work is
  `Context::runProcess(Runnable)` (process isolation). Cpu = off-carrier Rust; runProcess = off-carrier
  PHP; neither ever silently runs on the carrier.
- `Time::sleep(float $seconds): void` (reactor timer) · `Clock::nowNs(): int` (monotonic) ·
  `Clock::now(): float` (seconds) · `Clock::elapsedNs(int $sinceNs): int` · `Clock::elapsed(int $sinceNs): float`.
- `Net::connect(string $host, int $port, bool $tls = false): int` — an outbound reactor handle, then used
  with `Io`. **Non-blocking + deadline-cancellable:** it parks on writability (the connect-complete signal)
  and confirms the outcome, so a black-holed connect settles `Cancelled` on the context deadline instead of
  hanging; a refused connection surfaces as `HostFault`. TLS is not yet supported.
- Every primitive is **cancellation-aware**: a cancelled context releases a parked primitive as an
  event (never hangs — no poll).

## Completion — the raw signal (4-case tagged sum; consumer classifies)

`Completion` is a value with a PROPERTY introspection surface (8.4 hooks) — no `instanceof` ladder to read
an outcome:

- **Marks (properties):** `?string $identity` · `int $startedNs` · `int $endedNs` · `int $durationNs`
  (derived, `endedNs - startedNs`).
- **Status (for `match`):** `CompletionStatus $status`, a pure enum with one case per variant —
  `Completed | Cancelled | Threw | HostFault`. `match ($c->status) { … }` is the exhaustive read.
- **Predicates (bool hooks, derived from `$status`):** `$ok` (Completed) · `$failed` (Threw|HostFault) ·
  `$cancelled` · `$threw` · `$hostFaulted`.
- **Value extraction (methods):** `value(): mixed` (the Completed value, else a `LogicException`) ·
  `valueOr(mixed $default): mixed` (the Completed value, else the default). `$value` as a property lives
  only on `Completed`; these read it off any variant without ceremony.

> **Two-axis boundary marker (mechanism vs policy — do not erode).** These accessors report what the CALL
> DID (the outcome axis: returned / cancelled / threw / host-faulted) — that is mechanism, so it belongs on
> `Completion`. What a returned VALUE MEANS (a domain `Err`, retryability, an error category) is a DIFFERENT
> axis — policy, the consumer's. A `Completed` whose value IS a consumer `Err` is `$ok === true` here and
> lands in the consumer's Err channel there; both correct. So `$isErr`/`$errorCategory`/`$retryable` (which
> read the value) must NEVER land on `Completion`. That is what keeps ripht-php from needing to know `Err`.

The four variants (match with `instanceof` for variant-specific extras):

- `Completed(mixed $value)` — success (T). Even a consumer's `Err` returned by the work arrives as
  `Completed($errValue)` — ripht-php doesn't know `Err`; the consumer inspects the value.
- `Cancelled(CancelCause $cause, ?string $detail)` — supervisor stopped it. `CancelCause` =
  `Deadline | ParentCancel | SiblingFault | Explicit` (the scheduler knows why).
- `Threw(string $class, string $message, array{crossed_process?, contract_violation?} $provenance)` —
  the UNIT BODY threw; provenance is raw data for the consumer's classifier.
- `HostFault(string $reason)` — the SCHEDULER/REACTOR/HOST failed. **NOT a unit outcome** — the consumer
  routes it to supervision/shutdown, never into a finish.

## Projection carrier (crosses ANY Projectable)

- `Projectable` (marker) · `IdentityKeyed::identityKey(): string` (opt-in) ·
  `HasCapabilities::requiredCapabilities(): list<string>` (opt-in).
- **Ctor args MUST be wire-safe** — scalar, null, or arrays of those. `Wire::project` validates and
  **throws** (at project-time, naming the offending arg) on anything else. **Wire is NON-RECURSIVE in
  v1**: it does not project a nested `Projectable` or value object, so a `Runnable`/`Projectable` carrying
  a rich VO (a jev `Decision`, a domain object) must decompose it to scalars/arrays or carry an id and
  re-resolve far-side — a deliberate decomposition, not a silent dead reference. (Recursive projection of
  a nested Projectable is a candidate for a later stage; left out of v1 to stay lean.)
- `Wire::project(Projectable): array` — versioned `{v, class, args-by-name, id, caps}` (identity minted
  from ctor args, ⟂ outcome).
- `Registry::declare(class-string, list<string> $grantedCaps)` ·
  `Registry::rehydrate(array): object` — the rebuilt object, or a `Refused(class, reason)` (also an
  object; the return type is `object` because PHP forbids `object|<class>` — branch on `instanceof
  Refused`). Allowlist = capability gate; version skew / undeclared / missing / not-projectable /
  ungranted → `Refused` (a value; never instantiate, never throw).

## Cross-process execution (real fork — CPU/fault isolation)

Distinct from `Cpu::run` (Rust work-unit offload on a thread). Runs a serializable unit in a sibling
PROCESS and returns its outcome as a `Completion` (classified exactly like an in-process one) — this is
the honest home for running a PHP unit off the carrier:

- `Runnable extends Projectable` — the unit of cross-process work: a `__invoke(Context): mixed` that also
  projects (a closure can't cross a fork, so it's a Projectable, not a callable).
- `Context::runProcess(Runnable, ?callable $bootstrap = null): Completion|Refused` — project → cross →
  rehydrate far-side through the tier's `Registry` (gated) → invoke with a far context → project the
  `Completion` back; or `Refused` when the far tier didn't declare/grant it (never ran). The fiber parks
  until done; cancellation-aware.
- `Context::parallelProcess(list<Runnable> $works, ?callable $bootstrap = null): list<Completion|Refused>`
  — run N Runnables across sibling processes concurrently and return the FLAT results (each element IS the
  raw `runProcess` return, NOT wrapped in a `parallel`-style `Completed`). Prefer this over
  `parallel([fn($c) => $c->runProcess($a)])` for a cross-process batch — it removes the `->value->value`
  double-unwrap (read `$r->ok` / `$r->value()` directly, after an `instanceof Refused` check on the union).
  - **Far-side capabilities via `$bootstrap(Context $far): void`.** The child's root context is FRESH — it
    does NOT inherit the parent's live capabilities (a forked DB/socket handle corrupts). `$bootstrap`
    runs in the child on the fresh root BEFORE the Runnable and provides freshly REBUILT capabilities, so
    a Runnable can `need(Db::class)` far-side. It is fork-inherited (not projected), so it must build
    fresh instances and never close over a live parent handle — the composition root, re-run in the
    child. Without it, only a capability-less (pure-compute) Runnable works across the fork.
- A runProcess unit's RETURN crosses the fork back, so it must be **wire-safe** (a Projectable or
  scalar/array), same as its ctor Args — a non-projectable object return can't cross. (This is what
  closes the "Decision-as-outcome crossing": a Projectable Decision returns cleanly as `Completed`.)
- Proven mechanism (MVP M4: a Projectable crossed a real fork, ran far-side, outcome projected back,
  capability-refusal-as-value, identity survived). Reserved: a durable pre-forked WorkerPool over this.

## Channel — bounded fiber-to-fiber streaming (no native)

`Channel<T>`: `send(T)` (parks on full — backpressure), `receive(): T` (parks on empty; `ChannelClosed`
when closed+drained), `close()`, `isClosed()`.

- **Created bound to a context:** `Context::channel(int $capacity): Channel` — the governing context's
  cancel releases every fiber parked on it (a connection's channel bound to the connection scope, an SSE
  stream's to the request scope). This is where cancellation-awareness gets its owner.
- **Fan-in:** `Context::select(Channel ...$channels): SelectResult` — await the first ready channel;
  `SelectResult{channel, value, closed}`. Cancellation-aware. (Agent turns over many streams, a server
  across connections, worker result channels.)
- **Implemented (v1.5), same-scheduler only.** In-memory FIFO buffer + fiber park/resume (no native): a
  capacity-0 channel rendezvouses; `send` on a closed channel and a parked sender woken by `close` throw
  `SendOnClosed` (extends `ChannelClosed`); `close` is idempotent and drains buffered values before
  `receive` throws. An all-blocked cycle nothing can wake settles as `HostFault('deadlock')`, never a
  hang. A channel spanning a `runProcess` fork is RESERVED (it would need a socketpair transport).

## Named boundary decisions

- **Redaction of `Threw.message` across a crossing:** local crossings (fork / socketpair, same host,
  same user) are **trusted** — ripht-php carries the message verbatim and does NOT redact (redaction is
  policy). **Redaction is a consumer-egress concern** (when the consumer logs/stores/error-tracks). If a
  future crossing is over an untrusted/remote wire, this decision is revisited at that boundary.
- **Catch vs classify:** ripht-php catches (scheduler safety + cross-process) and surfaces the 4-case
  `Completion`; the consumer classifies `Threw` into its own model and escalates `HostFault`.
- **`HostFault` never enters a finish** — it's infrastructure, routed to supervision.

## Ratification

**v1 — ratified 2026-09-27 by both sides** (ripht-php + the consumer consumer). Changes after v1 are
ratified by both sides. The impl stages (C1–C7) implement exactly these interfaces — nothing more.
