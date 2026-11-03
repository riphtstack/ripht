# ripht-php SURFACE contract — v1.38

The PHP seam between **ripht-php (mechanism)** and its **consumers** (a plain PHP app or any framework).
This file IS the boundary: consumers code to it, ripht-php implements it, and any change is agreed by both
sides. Every interface here is exercised by the stage suite and the examples: `composer test`
(`tests/run.php`) runs each against the real host (`bin/ripht run`) or the test host. The
machine-checkable form is `src/Contract/*`; this doc is the authority for intent + the named decisions.
All PHP is **PHPStan level `max`** (`phpstan.neon`), `declare(strict_types=1)`.

## The separation (non-negotiable)

ripht-php is **mechanism only** and framework-agnostic. It contains **NO** outcome model
(`T|Err|Cancelled|Fault`), module system, or domain vocabulary — those are the consumer's. Anything here is
something a plain PHP app on Ripht also needs. The mechanism **catches**; the consumer **classifies**.

## Layering

```
consumers  →  ripht-php SURFACE (this file)  →  ripht_* native contract (CONTRACT.md)
                depend on the PHP surface only; never call natives
```

## Execution: Runtime · Context (nursery + supervision + scope carry)

- `Runtime::run(callable(Context $root): mixed $main): mixed` — boot the scheduler, make the root
  Context, run `$main` as the root fiber (bound to the scope it is handed), drive to completion, and
  return `$main`'s value. A `throw new Ripht\Unwind($v)` from `$main` returns `$v` once every child is
  awaited (a success: children are awaited, never cancelled). Any other throw from `$main` cancels the
  whole tree, awaits the children, reaps the root, and is then rethrown from `run()`. A cancellation
  that reaches `$main` is rethrown as `Ripht\Runtime\CancelSignal`, carrying its `CancelCause` (`->cause`)
  and optional `->detail`. `CancelSignal` and `Unwind` both extend `\Error`, never `\Exception` (v1.26,
  following v1.25), so an
  application's `catch (\Exception)` between the throw and the frame never swallows a cancellation or an
  early return. **Quiet interrupt exit** (v1.24): an uncaught root interrupt exits 130, a
  terminate 143, quietly, after teardown. A `CancelSignal` whose cause is `Interrupt` or `Terminate`
  that leaves `run()` and is never caught writes nothing (no fatal error, no trace) and ends the
  process with that status once the tree is reaped, so every `onReap` hook, duplex close, and `finally`
  has run. `run()` still rethrows it, so a caller can catch it and read `->cause`; every other cause
  ends as any uncaught throwable does. A child spawned but not yet started when the tree is cancelled settles
  `Cancelled` without running its body, so it registers no `onReap` (as in `parallel`). The await is
  cooperative: a child that never parks (a CPU loop) holds it; a second signal, or the host's stop
  bound after the first (2 s under `ripht run`), forces the process to exit (CONTRACT.md § signals). A
  deterministic construction (virtual time + controllable ordering) exists for reproducible tests.
- **Signals.** A non-deterministic `Runtime::run` opens the host's `signals` duplex endpoint when the
  host registers it (`Native\Duplex::tryOpen('signals')`; the test host and hosts without it return
  `null`, and the loop then runs without signals). The first SIGINT or SIGTERM the host observes
  cancels the root with `CancelCause::Interrupt` or `CancelCause::Terminate`; every parked fiber
  releases with that cause (descendants keep it, it never reads as `ParentCancel`), and `run()`
  rethrows it as `CancelSignal`. With the endpoint open, `$main` starts once the host acknowledged the
  subscription (its `subscribed` frame), or after at most 250 ms without it, so a signal sent as
  `$main` starts is delivered to the loop rather than forcing the exit; a run without the endpoint
  never waits. A deterministic Runtime never subscribes. Signals reach the loop only
  when it waits: fibers that keep each other ready without parking, or a CPU loop, see the cancel at
  their next park. Once a signal is observed, `ripht run` exits by that signal whatever PHP returns; a
  script that wants its own exit code on SIGTERM installs `pcntl_signal`, which owns the signal from then
  on (the last handler installed wins).
- `Scheduler::watchSignals(int $handle, \Closure(CancelCause): void $onSignal)` ·
  `unwatchSignals()` · `isWatchingSignals(): bool` — the daemon watch `Runtime::run` installs. One
  per scheduler (a second throws `LogicException`); it owns the handle (unwatch and end of stream
  close it). It never keeps `run()` alive and is never released by a cancel. While it is live a
  timer-only wait polls the reactor bounded by the soonest timer or deadline instead of sleeping, so
  a frame wakes it at once. A wait with only blocked fibers stays a deadlock (`HostFault('deadlock')`);
  a frame already waiting is read first, so a signal delivered before the deadlock wins. A fiber parked
  by `Context::awaitCancel` (v1.29) is the exception: with a hold parked and the watch live, the wait is
  unbounded when no timer or deadline is due.
- **Idle.** `Ripht\Runtime\Idle::after(float $seconds, \Closure(): void $callback)` (`$seconds` a
  positive, finite duration of at least 1 ns, else `Ripht\Runtime\IdleRefused`; fields `afterNs`,
  `callback`, `private(set)`), passed as `Runtime(idle: …)`, which installs it through
  `Scheduler::onIdle(int $afterNs, \Closure(): void $callback)` — one per scheduler (a second throws
  `IdleRefused`, a `LogicException`). An idle period starts when the loop first waits after fibers ran
  and ends when the next fiber steps; the callback fires **once per idle period** that reaches the
  threshold, so a loop parked for hours runs it once, not every `$seconds`. The threshold is measured
  on `Scheduler::now()`: under the deterministic runtime the wait jumps virtual time to the idle due
  point when it comes before the next wake, so the callback reads `now()` exactly there. While a period
  is open, the poll, `usleep`, and virtual-jump waits are bounded by the sooner of the next wake and the
  idle due point. If `now() + afterNs` exceeds `PHP_INT_MAX`, `Runtime::run()` cancels, drains, and
  reaps the root tree before throwing `ClockRefused`; the deadline is never saturated or truncated.
  The hook is not a park: it never keeps `run()` alive, never fires while the loop
  settles a deadlock, and never fires after the loop drained. The callback takes no arguments and runs
  on the loop outside every fiber (like the signal callback): a park inside it throws, and any throw is
  caught into `Scheduler::faults()` with the hook left installed. Fiber-local storage is out of reach
  there (`get`/`with` throw `Unbound`, `find` returns null), as in any loop callback. It may schedule work through a captured `Context::spawn`, which runs next turn and ends
  the period. `gc_collect_cycles()` there runs collected objects' destructors inline, not in PHP's GC
  destructor fiber (8.5.10 `Zend/zend_gc.c:2095-2098` branches on `EG(active_fiber)`). Uninstalled,
  it costs one null check per wait.
- ~~`Runtime(bool $deterministic = false, ?Registry $registry = null, ?\Closure $onScopeDerived = null,
  ?\Closure $onTeardownFault = null, ?string $comprootClass = null, array $configSnapshot = [],
  list<string> $secretKeys = [], ?string $autoloadPath = null)` — the fork and config inputs are covered
  under § Cross-process execution and § Config; `$registry` is the process-crossing allowlist for `runProcess`
  (core input, seeded to the root Context, inherited immutable);~~ — superseded 2026-09-29, see [§ Apps and boot files](#apps-and-boot-files)
- `Runtime(bool $deterministic = false, ?\Closure $onScopeDerived = null, ?\Closure $onTeardownFault = null,
  ?Apps $apps = null, ?Idle $idle = null, float $heldClockLimit = 10.0, int $wallFromNs = 0)` — `$idle` installs the scheduler
  idle notification (below). `$heldClockLimit` (v1.23) is the real-seconds limit on an explicit duplex
  clock hold (§ Std streams · Duplex, `holdTime`); a value that is not positive and finite throws
  `Ripht\Runtime\ClockRefused`. `$wallFromNs` (v1.30) is the nanoseconds the deterministic wall clock
  had already run at start (§ Testing); a negative value throws `ClockRefused`.
  `$apps` declares the boot files this Runtime can run (§ Apps and boot files): the
  root boots `main`, and `runProcess` crosses into any declared app by name; it is seeded to the root
  Context and inherited immutable. `$onScopeDerived` is the consumer's
  `(Context $parent, Context $child)` sink for scope-derivation tracing, fired on every `withCarried`;
  `$onTeardownFault` is its DUAL — an `(int $scope, FaultSnapshot $fault, Completion $completion)`
  diagnostic sink, seeded to the root and inherited immutable down the whole tree, that RECEIVES a
  teardown hook's swallowed fault (see `onReap`). Observability only: it never changes teardown control
  flow — every hook still runs and nothing is rethrown. **`onTeardownFault` MUST record-and-return
  promptly; it must not block, park, yield, or perform blocking IO — teardown correctness depends on it**
  (a blocking sink wedges the LIFO release of every remaining resource in the chain; ripht cannot force
  non-blocking inside a consumer Closure, so this is a contract, not an enforced guard). `$fault` is a
  recorded VALUE — `Ripht\Outcome\FaultSnapshot` (`$class`, `$message`, `$frames`), never the live
  `\Throwable`: its frames come from the same `Threw::framesFrom` field-selection that DROPS argument
  values, so a sink that logs/stores it cannot re-expose the secrets/PII the crossing dropped. `$scope`
  is the faulting scope's `spl_object_id` — an int DISCRIMINATOR to correlate/group faults, dual to
  `Progress`'s `$source`, NOT the live scope (which is mid-teardown and half-torn-down; handing it out
  would let a consumer act on a destroying object). Like `Progress.source`, `spl_object_id` is recycled
  on free, so `$scope` is unique only among CONCURRENTLY-LIVE scopes — correlate within the teardown
  event, never as a stable global id. A diagnostic needing richer scope context (carried env, deadline,
  tree position) PROJECTS those into `FaultSnapshot` as values at the catch — never receives the live
  scope. A throw FROM the sink is contained and dropped — the one acceptable drop (completing teardown
  outranks reporting a bug in the reporter, and there is no third level to escalate to). With no sink,
  a throwing hook is swallowed.
- **Work-callable signature (pinned):** `spawn`/`parallel` invoke work as **`$work($childContext)`** —
  the child Context is PASSED (authority-by-parameter at the spawn boundary; work never closes over it).
- `Context`:
  - `spawn(callable(Context): mixed): void` — fire a fiber BOUND to this context (nursery). No await.
  - `parallel(list<callable(Context): mixed>, ?int $maxInFlight = null): list<Completion>` — throws
    `LogicException` outside a scheduled fiber (as does `parallelProcess`, below) — concurrent,
    raw completions positional, cancelled backfilled, **never throws**; optional bounded concurrency.
    Once every slot settles, both fan-out methods release their recursive launcher and its captured
    work list before returning; completed work callables and projected work objects are not retained.
  - `child(): Context` · `withDeadline(float): Context` (min-only) · `cancel()` · `cancelled(): bool` ·
    `remaining(): float`. `withDeadline` preserves its existing immediate deadline for zero or a
    negative finite value; a non-finite, unrepresentable, or absolute-overflowing deadline throws
    `Ripht\Runtime\ClockRefused` before the node is derived.
  - `effectiveCancelCause(): ?CancelCause` (v1.37) — the effective cause at this context, or `null`
    while it is not cancelled. Its own elapsed deadline reads `Deadline` (`Grace` under a shield),
    its own cancel keeps its exact cause, and an ancestor's explicit cancel reads `ParentCancel`.
    A shield stops the ancestor walk.
  - <a id="diagnostics"></a>`diagnostics(): Ripht\Runtime\Diagnostics` (v1.36) — a snapshot of this context's
    subtree (this context and every context derived from it), for tests and diagnostics, not a metrics API.
    `Diagnostics` is `final readonly` with two `int` fields:
    - `liveBindings` — fiber-local records held by fibers whose body has not ended and whose bound context
      lies in the subtree. Computed at read time by walking the scheduler's live records (no cost on spawn
      or resume; a read costs one pass over the live fibers and their ancestor chains). The root counts
      every live record in the run, an unbound fiber's included. "The root" is the Runtime's root
      context, the one `$main` receives when no boot file is in use. With a boot file, `$main` receives
      a `withCarried` child of that root: its reading covers its own subtree and leaves out unbound fibers
      and anything bound outside it. The run-wide reading, under a boot file too, is
      `Scheduler::current()->diagnostics()` (§ Testing).
    - `wakes` — how many times a fiber bound in the subtree resumed from a park, whatever ended the park:
      a timer, I/O readiness, a channel peer, a join, a shield's end, a cancel, a deadline, a hold's end.
      A fiber's start is not a wake. A resume costs one increment on the fiber's binding; when the binding
      ends (the fiber finishes or rebinds) its count moves onto the bound context and every ancestor, and a
      read adds the counts of the subtree's live bindings to that. A resume of a fiber with no bound context
      counts nowhere. Each bind allocates one small binding record. A fiber rebound to a shield counts there,
      and the shield's parent link carries the count up. The `shielded` node's parent is the context it was
      called on. A Duplex drain's shield hangs under the context the duplex loop fiber is bound to when the
      drain starts, else under the Runtime's root context, and has no parent only on a scheduler with no
      root context.
    Adding `diagnostics()` to `Ripht\Contract\Context` is a breaking change for any other implementer of
    that interface.
  - `interrupt(): void` (v1.24) — cancels this context as a user interrupt: cause `Interrupt`, the
    cause SIGINT delivers. Parked fibers release with `CancelSignal(Interrupt)`; one that leaves `run()`
    uncaught exits 130 quietly (`Runtime::run`, above). A prompt reading Ctrl-C calls this, not `cancel()`.
  - `checkpoint(): void` (v1.26, following v1.25) — a cooperative cancellation point for work that never parks (a CPU loop):
    returns at once on a live context; on a cancelled one throws the `CancelSignal` a park would
    deliver, with the exact cause (`Deadline`, `Explicit`, `ParentCancel`, `Interrupt`, `Terminate`,
    `SiblingFault`, and `Grace` (v1.32) under a shield) and no detail. Inside a framed work it settles that work `Cancelled` with the cause.
  - `awaitCancel(): never` (v1.29) — the explicit daemon hold: park the calling fiber until this context is
    cancelled, then throw the `CancelSignal` that cancel carries (`Explicit`, `ParentCancel`, `Deadline`,
    `Interrupt`, `Terminate`, `SiblingFault`, `Grace` (v1.32); it extends `\Error`, so `catch (\Exception)` never swallows
    it, and inside a framed work it settles `Cancelled`). Its wake sources are exactly four: a cancel of this
    context or of an ancestor, a deadline on either, a cancel or deadline of the context the holding fiber runs
    under (a hold on the root by a fiber under `withDeadline` ends at that deadline), and a signal frame from the
    live signal watch (which cancels the root). It never ends on a timer and never wakes to check: with nothing else due the loop
    blocks in the reactor with no bound (`ripht_fd_poll(null)`), so an idle hold costs zero wakeups. The
    live watch counts as a wake source for a hold only: a plain channel wait beside it is still a
    deadlock when nothing can wake it, and while a hold is parked deadlock detection for such waits is
    suspended, because the hold is a wait something external ends. A context already cancelled throws at
    once without parking (as `checkpoint()` does). A hold nothing can end (the deterministic runtime or a
    host without the `signals` endpoint, no other fiber that could cancel, no deadline anywhere) settles
    `HostFault('hold_unwakeable')` immediately instead of hanging; a deadline or a sibling's cancel still
    ends it there, on the virtual clock under the deterministic runtime. Holds leave every other fiber's
    scheduling alone: they add no timer, no ready entry and no clock movement, and release in the loop's
    wake order after timers, fd parks and channel waits. A `pcntl_signal` handler does not run while a hold is
    blocked: PHP runs handlers between opcodes and the loop sits in a native wait with no bound (measured: a
    `SIGUSR1` handler that called `cancel()` never ran under a hold). A script that installs one releases the hold
    through a signal frame, a sibling fiber's `cancel()`, or a deadline. A non-zero `max_execution_time` ends a hold
    whatever the host, and which fatal error ends it is a property of the loop's wait: a loop whose only wait is the
    hold dies by PHP's hard stage (exit 124 at the limit plus the 2 s hard timeout, no stop hooks), a loop with any
    bounded wait (a timer, a deadline, an idle point) gets the soft fatal error at the limit itself (exit 255); under
    a supervising host the parent restarts the worker either way. CONTRACT § signals says where a hold's 0 comes from (a
    `CliRequest`'s default override, a fork child's start entry, or the host's explicit entry); a host that runs a
    daemon hold leaves it 0.
    End of stream on the signal watch (the host closed it, or only half-closed its write side: both read as end of
    stream) ends the watch, and a hold in the process that observes signals then settles `HostFault('hold_unwakeable')`;
    that is unchanged by this row. Windows registers no `signals` endpoint, so a hold there with no deadline settles
    `hold_unwakeable` at once. A crossing child (`runProcess`) has no signal
    watch, so a hold there with no deadline settles `HostFault('hold_unwakeable')` at once, a parent's deadline does
    not change that, and a deadline taken inside the child (`withDeadline`) ends it with `Cancelled(Deadline)`.
    **Ruling (2026-10-04): `hold_unwakeable` in a crossing child depends on what is registered, it is not permanent.**
    Wakeability is "a registered source can end the park": a live signal watch, a timer or deadline, a fiber parked on
    a handle that cancels. Today a child registers none, so its hold faults. The planned child-death row (F-P41: the
    child learns of its parent's death through a kernel event, never by polling `getppid`) will register such a
    source in the child; a hold there then parks until the parent dies or its own context or deadline cancels it,
    which is bounded by the parent's lifetime and needs no scheduler special case. F-P41 must register the source
    explicitly (preferably through the existing watch, so the death cancels the root with a cause), must not poll,
    and must update the `hold_unwakeable` cases in `tests/hold_children.php` deliberately. It must not make
    `parkHold` aware of crossing children. One more requirement for F-P41: today a child hold under a 20 s deadline
    outlives a `kill -9`'d parent by the full remaining time (measured in the review), because end of stream on the
    watch faults the hold; the child's parent-death watch needs end of stream to mean cancel, which changes the watch
    semantics for that watch only. Two facts make "register it through the existing watch" a semantics change and
    not just a new handle: the scheduler keeps a single watch slot (`Scheduler::watchSignals` throws
    `a signal watch is already live` for a second one), and `CancelCause` has no parent-death member (Deadline,
    ParentCancel, SiblingFault, Explicit, Interrupt, Terminate). A daemon hold still belongs in the process that observes signals.
    Throws `LogicException` outside a
    scheduled fiber.
    The scheduler counts loop waits for diagnostics (`Scheduler::diagnostics()->waits`, § Testing).
  - `shielded(callable(Context): R $work, float $grace): R` (v1.32) — run `$work` to completion even when
    this context is cancelled, bounded by `$grace` seconds alone: the teardown that must finish (a flush, a
    rollback, a goodbye frame) from a unit that is already cancelled, or from its `onReap` hook. `$work` runs
    as a framed child of a shield node S, handed S. S keeps its parent link, so `carried()`, the declared
    apps, `onScopeDerived` and `onTeardownFault` resolve as for any child, but the cancel walk stops at S:
    `cancelled()`, `checkpoint()` and the cause a park reads never look past it, so no cancel above S, of any
    cause, reaches the unit. S's deadline is `$grace` from now and ignores every deadline above it, except
    that a shield nested inside another is capped by the enclosing shield's deadline. It is an ordinary
    context deadline: the loop wakes on it like any other, with no polling. Everything the unit spawns
    (`spawn`, `parallel`, `child`, `withDeadline`) hangs under S, so it inherits the shield and its deadline
    is the tightest along the chain. When the grace runs out, S's whole subtree is cancelled with
    `CancelCause::Grace`, and once the unit's frame has settled, `shielded` throws `CancelSignal(Grace)`:
    also when the unit returned and the grace ran out while the frame awaited its children, and when the
    unit caught the cancel and returned, and when the unit returns after its grace without ever parking (a
    CPU-bound unit on the real clock; the deterministic clock does not move during CPU work). Otherwise it returns the unit's value (an `Unwind` thrown by the
    unit returns its value, as in any frame) or rethrows the object the unit threw. Either way it returns only after the frame awaited every child
    the unit spawned. The calling fiber parks meanwhile, and nothing but the unit's end releases it: a cancel
    of the caller's own context does not. A `withDeadline` inside S tighter than the grace reads as
    `Deadline`; a looser one is capped to the grace and reads as `Grace`, as do S's own deadline and a nested
    shield's capped one. `$grace` must be a positive, finite
    duration of at least 1 ns, else `Ripht\Runtime\ClockRefused`. Outside a fiber the scheduler runs
    (before or after `run`, in a user-created `\Fiber`, in the root's teardown after the loop drained) it
    throws `Ripht\Local\Unbound` (`Unbound::noFiberFor('Context::shielded')`) and never re-enters the loop.
    Call it from a fiber running under this context or one of its descendants (its unit, the unit's
    children, or this context's own `onReap` hooks): S is not tracked by this context, so this context's
    reap does not wait for it, and a fiber under an unrelated context that calls `shielded` on a captured
    context can see that context reaped, and its channels closed, while S still runs. Signals: a signal frame cancels the root, so
    a first or later frame never reaches a running shield, and the grace stays its only bound inside the
    loop (`tests/shielded_signals.php` case a). The host bounds the process, not the shield (v1.33): a second SIGTERM or
    SIGINT ends the process at once; the first gives PHP the host's configured stop bound, within which a
    shield's grace is the only limit (CONTRACT.md § signals, Forced exit). The forced exit ends a running
    shield with the process (measured: two SIGTERMs 100 ms apart end a shield with a 5 s grace 117 ms after
    the first, with `ripht: SIGTERM, exiting without PHP shutdown`). The bound is 2 s under `ripht run` and
    the test host by default, so there a shield that runs after a signal finishes only inside that 2 s
    window; a host sets its own with `EngineProcess::observe_signals_within` (the test host's
    `--signals-stop-bound=<ms>`). Adding `shielded` to `Ripht\Contract\Context` is **breaking for
    any other implementer of that interface**, which must add the method.
  - `onReap(callable): void` — LIFO, un-skippable, receives the raw `Completion`. Every hook is
    always attempted and a throwing hook is NEVER rethrown (teardown must complete); its throwable is
    RECORDED to the Runtime's `onTeardownFault` sink. Recording is observability only — it never alters
    teardown ordering or completion, and with no sink wired the throw is swallowed. `onReap` on a DERIVED
    scope node (`child`/`withCarried`/`withDeadline`) fires when that node's creating scope reaps,
    cascaded LIFO: `Completed(null)` on a clean drain, `Cancelled` when the node was cancelled.
  - `forgetReap(callable): void` (v1.23) — withdraws the most recently registered `onReap` hook
    identical (`===`) to the argument, keeping the others in LIFO order; a no-op when it is absent or
    once the scope has started reaping. A `Duplex` withdraws its own hook at teardown, so a channel that
    ends before its scope is not kept reachable by that scope.
  - Scope carry (hierarchical, subtree-scoped, OPAQUE): `carried(): mixed` — the value carried on this
    scope, resolved from the nearest ancestor that set one (null if none) · `withCarried(mixed): Context`
    — derive a child scope carrying a replacement value (shadows this scope for its subtree only; this
    scope is untouched), firing `onScopeDerived`.
  - **The value is OPAQUE to core** — core never types, keys, or inspects it. The consumer owns its type
    (an `Env` struct is the idiom) and binds typed dependencies from it AT DISPATCH through its own
    explicit factory: `$c->spawn(fn (Context $ch) => Unit::fromEnv($ch->carried())->run($ch))`. A unit
    reads its own typed fields, NEVER `carried()` in its body — resolution happens at the dispatch edge,
    not by ambient lookup. A single sanctioned `Env::of(Context): Env` unwrap is the one place `carried()`
    is read (a consumer static-analysis rule enforces this; it keeps the model from becoming an ambient
    service locator).
  - **Override is immutable derivation.** `withCarried($v)` returns a NEW child scope (a real supervised
    node) — the parent is unchanged, so an operation-scoped value derived on a `child()`/`withCarried`
    never leaks to a longer-lived scope. The consumer computes the replacement (e.g. a `clone`-with of its
    `Env` shadowing one slot) and hands the resulting `mixed` to `withCarried`; core just carries it.
  - **Registry is NOT a carried value** — it is a `Runtime` input (above), a separate axis, inherited
    immutable so a child can never widen the process-crossing allowlist. `runProcess` reads it from the
    context's inherited core field.
  - Progress carry — the OUTPUT edge, DUAL to carried's input edge (opt-in, subtree-scoped):
    `withProgress(Channel<Progress> $sink): Context` derives a child scope carrying an upward progress
    sink · `report(mixed $body): void` reports one opaque update to the nearest inherited sink ·
    `observed(): bool` is true iff a sink is inherited. The sink resolves nearest-ancestor-first exactly
    like `carried()`, so it inherits down the WHOLE subtree with NO channel re-threading and a nested
    `withProgress` shadows it for its own subtree. Where `carried()` flows a consumer's services DOWN for
    the work to read, `report()` flows updates UP for a consumer reading `$sink` while the work runs.
  - **`report()` is core-stamped, non-blocking, and drop-on-full.** Core builds
    `new Progress(spl_object_id($this), $body)` and `offer()`s it — the work supplies only a `$body`,
    never constructs a `Progress`, never touches the raw channel, and cannot spoof `source` (the shared
    fan-in sink is write-only from the work's side). It NEVER blocks or faults the observed work: a full
    or closed sink DROPS the update (latest-state, not an audit log — an observer must never alter what it
    observes), and an unobserved scope makes `report()` a zero-cost no-op (the anti-hook-zoo property:
    one opaque upward channel, never `onStep`/`onPercent`/`onMilestone`). `observed()` gates an expensive
    `$body` a no-op would still cost to build. Unlike `withCarried`, `withProgress` does NOT fire
    `onScopeDerived` (that hook traces carried-value derivation; progress is the orthogonal output axis,
    as `withDeadline` also derives without firing it).
  - **`Progress`** (`Ripht\Progress`, a top-level `final readonly` value beside `Io`/`Std`/`Duplex`):
    `int $source` (the reporting scope's `spl_object_id`, a mechanism provenance discriminator) ·
    `mixed $body` (fully opaque, consumer-owned). **Coroutine-scoped:** a live `Channel` cannot cross a
    worker PROCESS, so only a work in this process reports upward. **Demux lifetime:** `spl_object_id` is recycled after a scope is
    freed, so `source` is unique only among CONCURRENTLY-LIVE scopes — a consumer ties per-source state
    to that source's scope completion or a recycled id will mis-map a later scope's updates.
- **Structured concurrency by construction:** a context's close AWAITS/CANCELS every child it spawned.
  Orphan fibers are impossible; a context cannot report `Completed` while a child is live.

## Fiber-local storage: `Ripht\Local`

Per-fiber values for code that takes no parameters (a property hook, a render, a deep helper), held by
the scheduler that owns the fibers.

Fiber-locals carry **execution context** — what is running now (a request, a trace span, a render
tracker). **Configuration stays on the scope tree** (`withCarried` / `carried()`): an override there is
audited (`onScopeDerived`), crosses processes (the app's config slice), and is resolved once at the
dispatch edge. A fiber-local holding config gives up all three for ambient reads (v1.19).

- <a id="shared-and-unshared"></a>**`Local\Shared` · `Local\Unshared`** (v1.31) — traits. A class that
  uses one is a fiber-local value: an instance is bound for an extent, and the class is the key, so
  there is one binding per class in a fiber and nothing to hold or declare. An abstract base that uses
  the trait gives all its subclasses one binding.
  - `static current(): ?self` — the instance bound in the current fiber, or null when none is. One
    lookup. `?self`, not `?static`: the subclass instance bound under the base's key is a valid result.
  - `bound(\Closure(): R $body): R` — bind this instance for `$body`'s extent in the current fiber and
    return what it returns. The previous binding (or its absence) is restored when `$body` returns or
    throws, including a `CancelSignal` from any cancel cause and an `Unwind`; nested calls shadow.
  - `static unbound(\Closure(): R $body): R` — run `$body` with nothing of this class bound, restoring
    the previous binding after, also on a throw.
  - All three throw `Local\Unbound` (`Unbound::noFiberFor()`, naming the call) outside a fiber the scheduler runs; there is
    no fallback value.
  - A subclass that uses the trait again starts its own key: with a base and such a subclass both
    bound, the base's `current()` returns the base binding and the subclass's returns its own.

| Trait | A fiber spawned during the extent |
|---|---|
| `Shared` | keeps the instance bound at spawn, after the parent's extent ends too (a fire-and-forget spawn can outlive it). It is the same object, so a mutable instance is shared both ways |
| `Unshared` | starts with nothing of this class bound |

- **Ownership.** Each `Runtime::run` builds one scheduler, and that scheduler owns every fiber's record:
  a fiber spawned by the scheduler starts with a copy of the spawning fiber's `Shared` bindings (a
  copy-on-write array copy) and no `Unshared` ones; the record is released when the fiber's body ends, and
  every record goes when the run ends. The record is found from the running fiber through the
  scheduler's map, whose fiber key is weak so the map never keeps an abandoned fiber alive.
- **The one static.** `Scheduler::$current`, the scheduler `run()` sets and restores, is the single
  static anchor of this storage: it mirrors PHP's own `Fiber::getCurrent()`, and PHP gives userland no
  other way from a fiber to its scheduler. `Ripht\Local` and the scheduler declare no other static
  property, function static, or namespace constant (`tests/local_static_audit.php`).
- **Spawn points.** `spawn`, `parallel`, `parallelProcess`, and the `Runtime::run` root (which starts
  empty) create every scheduled fiber through `Scheduler::fiber()`. `parallel` and `parallelProcess`
  read the caller's record once, at entry, so a `maxInFlight` refill inherits from the caller, never
  from the sibling that launched it. A Duplex `onEvent` handler runs in the loop fiber, so it sees the
  record captured at `Duplex::open`; Duplex's shield rebinding changes cancellation, never bindings. An
  `onReap` hook and the `onTeardownFault` sink run in the reaping fiber and see its record.
- **Outside a scheduled fiber every call refuses.** Before `run`, in `bootScope`, in loop callbacks
  (`onSignal`, `onCancel`), in `reapAsRoot`, in a user-created `\Fiber`, in a foreign event loop's fiber
  (`Interop\Revolt`), and in PHP's destructor fiber: `current()`, `bound()` and `unbound()` throw
  `Local\Unbound` (`Unbound::noFiberFor()`, naming the call).
- **Lifetime.** A fiber's record is released when its body ends — by return, throw, or destruction while
  suspended — so a finished fiber that stays referenced holds none of its values.
- **Nothing crosses a process.** `runProcess` and `parallelProcess` hand the far unit no fiber-local
  value, spawned or in-process under the deterministic runtime (which runs the far unit with an empty
  record). A value the far side needs crosses as a named `$cross` override and is bound there with
  `bound()`. The deterministic runtime behaves identically to the real one.

The API below is superseded 2026-10-05 (v1.31) by [`Local\Shared` · `Local\Unshared`](#shared-and-unshared). Breaking for consumers of
that API:

- `Key`, `Slot`, `Cell`, `Inheritance` and `Unbound::inFiber()` are gone, with no aliases.
- A read outside a scheduled fiber now throws `Unbound` where `find()` returned null and `bound()`
  returned false: code reading in `onSignal`/`onCancel`, a destructor or a foreign loop's fiber refuses.
- `Snapshot` has no replacement: a `Shared` instance is the same object on both sides of a spawn.
- A key is a class, so two independent values of one meaning need two classes.

* ~~`Local\Key<T>` — immutable. `new Key(Inheritance $inheritance)` (required, no default).~~
  * ~~`with(T $value, callable(): R $body): R` — bind for `$body`'s extent in the current fiber and return
    what it returns. The previous binding (or its absence) is restored when `$body` returns or throws,
    including a `CancelSignal` from any cancel cause and an `Unwind`; nested `with()` calls shadow.~~
  * ~~`get(): T` — the bound value; throws `Local\Unbound` when nothing is bound.~~
  * ~~`find(): T|null` — one lookup; null when unbound or outside a scheduled fiber; never throws. The
    read for a hot path where the key is unbound most of the time. A key whose values may be null uses
    `bound()` to tell the two apart.~~
  * ~~`bound(): bool`.~~
* ~~`Local\Slot<T>` — mutable, one value per fiber. `new Slot(\Closure(): T $initial, Inheritance
  $inheritance)`; `$initial` runs lazily on a fiber's first `get()` (never shared, so a mutable initial
  object cannot leak between fibers). `get(): T` · `set(T $value): void`.~~
* ~~`Local\Inheritance` — `Inherit` · `Snapshot` · `Isolate`, deciding what a fiber spawned by the
  scheduler receives from the fiber that spawned it:~~

| ~~Policy~~ | ~~`Key` (immutable)~~ | ~~`Slot` (mutable)~~ |
|---|---|---|
| ~~`Inherit`~~ | ~~the child sees the value bound at spawn, and keeps it after the parent's extent ends (a fire-and-forget spawn can outlive it)~~ | ~~the child shares the parent's cell: `set()` is seen both ways. The cell exists from the parent's first `get()`/`set()`; a child spawned before that touch starts its own cell~~ |
| ~~`Snapshot`~~ | ~~identical to `Inherit` (an immutable value cannot tell a copy from a share)~~ | ~~the child starts from the parent's value at spawn and is independent after; the copy is shallow (an object value is the same object)~~ |
| ~~`Isolate`~~ | ~~the child starts unbound~~ | ~~the child starts from `$initial`~~ |

* ~~**Declaring a key.** PHP refuses `new` in a class constant, so a key is a namespaced constant
  (`const REQUEST_ID = new Key(Inheritance::Inherit);`) or a property with a `new` default
  (`private(set) Key $requestId = new Key(Inheritance::Inherit)` with `@param Key<string>`). PHPStan
  does not read `@var` on a namespaced constant, so the property form is the one that carries `T` to
  static analysis (`examples/fiber_local.php`).~~ — superseded 2026-10-05 (v1.31) by [`Local\Shared` · `Local\Unshared`](#shared-and-unshared).

## Transparent primitives (no await — each `Fiber::suspend`s internally)

Static facades over the ambient scheduler; the caller writes straight-line code:

- `Io::read(int $handle, int $max = 65536): string` · `Io::write(int $handle, string $data): int` — the
  single low-level ops (one call under-delivers on a full/non-blocking buffer). The full-guarantee helpers:
  `Io::writeAll(int $handle, string $data): int` (writes EVERY byte, parking on writable for backpressure),
  `Io::readAll(int $handle): string` (to EOF), `Io::readExactly(int $handle, int $len): string` (exactly
  `$len` or throws on early EOF / negative length). `Io::accept(int $handle): int` is **RESERVED** — it
  throws; a server accept loop needs a listener native the `ripht_*` floor does not provide.
- ~~`Cpu::run(int $workUnits): void` — offload CPU work (Rust-side work-units) OFF the carrier thread; the
  fiber parks until done (`ripht_offload_thread`). It takes work-UNITS, **never a PHP closure**: the
  engine is non-ZTS, so a closure cannot run off the carrier — accepting one and running it inline would
  silently freeze every fiber (the exact opposite of the contract). Off-carrier PHP work is
  `Context::runProcess(Runnable)` (process isolation). Cpu = off-carrier Rust; runProcess = off-carrier
  PHP; neither ever silently runs on the carrier.~~ — superseded 2026-09-29 (v1.13) by
  [`Cpu::burn`](#cpu-burn), a rename: the method runs a fixed built-in loop and does no caller work.
- <a id="cpu-burn"></a>`Cpu::burn(int $iterations): void` — run `$iterations` passes of a built-in Rust
  busy loop on a helper thread, OFF the carrier; the fiber parks until it ends (`ripht_offload_thread`).
  It computes nothing: a known amount of real CPU load that never stalls the runtime (tests, examples,
  load probes). No PHP runs off the carrier — the engine is non-ZTS. Real Rust work is a named job through
  `Offload::call`; off-carrier PHP work is `Context::runProcess(Runnable)` (process isolation).
- `Offload::call(string $job, string $input): string` — run a NAMED Rust job the host registered
  (`registry.offload()?.job(...)`) on the floor's thread pool, OFF the carrier; the fiber parks until the
  one reply and gets its bytes back (`ripht_offload_call`, CONTRACT.md § offload jobs). Bytes in, bytes out,
  binary-safe, no size limit. A job's error throws `Ripht\Offload\JobFailed` (settles `Threw`; the message
  names the job and carries the job's text, `$job` is readable); a job panic throws
  `ReactorFault('offload: job_panicked')`, an unregistered name `ReactorFault('offload_call: unknown_job')`
  (both settle `HostFault`). Cancellable: a deadline or cancel releases the park and closes the handle; the
  job runs to its end and its result is discarded. Under `ripht run` no jobs are registered.
- `Time::sleep(float $seconds): void` (reactor timer) preserves zero and negative finite values as an
  immediate scheduled yield; a non-finite, unrepresentable, or absolute-overflowing duration throws
  `Ripht\Runtime\ClockRefused` before parking. `Time::sleepNanoseconds(int $nanoseconds): void` (v1.38)
  preserves every integer nanosecond exactly, including `PHP_INT_MAX` when the absolute due point fits;
  zero is a scheduled yield, and a negative or absolute-overflowing value throws `ClockRefused`. ·
  `Clock::nowNs(): int` (monotonic) ·
  `Clock::now(): float` (seconds) · `Clock::elapsedNs(int $sinceNs): int` · `Clock::elapsed(int $sinceNs): float`.
- `Net::connect(string $host, int $port, bool $tls = false): int` — an outbound reactor handle, then used
  with `Io`. **Non-blocking + deadline-cancellable:** it parks on writability (the connect-complete signal)
  and confirms the outcome, so a black-holed connect settles `Cancelled` on the context deadline instead of
  hanging; a refused connection surfaces as `HostFault`. TLS is unsupported (refused `tls_unsupported`).
  In a deterministic runtime `Net::connect` refuses (a `ReactorFault` → `HostFault`) instead of reaching
  the network — closed by default; a test fixtures transport with `Scheduler::pipe()` + `Io`.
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
- **Failure extraction (methods, the outcome-axis MIRROR of the above):** `err(): string` (a normalized
  failure message — `Threw` → `class: message`, `Cancelled` → `cancelled: Cause (detail)`, `HostFault` →
  `host fault: reason`; throws a `LogicException` on `Completed`, implemented per-variant so a new variant
  must declare its own) · `errOr(mixed $default): mixed` (the failure message, else the default). It reads
  the CALL's failure payload, NEVER the returned value's meaning (see the two-axis marker below); it is a
  flattened string, deliberately NOT a monadic `E` (the three failure payloads differ; a typed `Result<T,E>`
  is a consumer's to layer). `valueOr`/`errOr` evaluate a `callable` default lazily, handed the completion.
- **`Ripht\Unwind` — the sanctioned early return (settles `Completed`, never `Threw`):**
  `throw new Ripht\Unwind($value)` from anywhere in a work unwinds straight to the supervision frame and
  settles that work as `Completed($value)` — the same outcome as returning `$value`, but reachable from
  deep in a call tree without threading a return through every frame. It extends `\Error` (v1.26), so
  a `catch (\Exception)` on the way never stops it. It is caught BEFORE the generic
  `Throwable` (so it never reads as a fault), and the work's spawned children are still AWAITED (it is a
  success, not a cancel). The mechanism stays agnostic about what `$value` MEANS — the consumer classifies
  the resulting `Completed` (e.g. as a `Result::ok($value)`).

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
  `Deadline | ParentCancel | SiblingFault | Explicit | Interrupt | Terminate | Grace` (the scheduler knows
  why; `Interrupt`/`Terminate` are a SIGINT/SIGTERM delivered through the `signals` endpoint, and
  cross a fork by name like the rest). `Grace` (v1.32) is a shield's grace running out
  (`Context::shielded`). **Breaking for exhaustive matches:** a consumer that matches `CancelCause`
  exhaustively (a `match` with no `default`) must add the `Grace` case, or that match throws
  `\UnhandledMatchError` the first time a grace runs out.
- `Threw(string $class, string $message, array{crossed_process?, contract_violation?} $provenance, …,
  list<array{file, line, function}> $frames = [])` — the UNIT BODY threw; provenance is raw data for the
  consumer's classifier, and `$frames` are the captured `file:line` backtrace frames taken AT THE CATCH
  (throw site first, then `getTrace()` outward, capped at `Threw::MAX_FRAMES = 50`; optional and last).
  Frames are field-selected `{file, line, function}` — `getTrace()`'s `args`/`object` are dropped. `$frames` cross a fork verbatim; they are raw data for the
  consumer's classifier/trace, never a classified fault. Read via `$threw->frames`; `err()` is unchanged
  (`Class: message`, no frames).
- `HostFault(string $reason)` — the SCHEDULER/REACTOR/HOST failed. **NOT a unit outcome** — the consumer
  routes it to supervision/shutdown, never into a finish.

## Projection carrier (crosses ANY Projectable)

- `Projectable` (marker) · `IdentityKeyed::identityKey(): string` (opt-in) ·
  `HasCapabilities::requiredCapabilities(): list<Capability>` (opt-in). A `Capability` is a CASE of an
  enum implementing `Ripht\Contract\Capability` (which `extends \UnitEnum`), so a grant is type-checked,
  not a magic string.
- **Ctor args MUST be wire-safe** — scalar, null, or arrays of those. `Wire::project` validates and
  **throws** (at project-time, naming the offending arg) on anything else. **Wire is NON-RECURSIVE**: it
  does not project a nested `Projectable` or value object, so a `Runnable`/`Projectable` carrying a rich
  value object must decompose it to scalars/arrays or carry an id and re-resolve far-side — a deliberate
  decomposition, not a silent dead reference.
- `Wire::project(Projectable): array` — versioned `{v, class, args-by-name, id, caps, fp}` (identity
  minted from ctor args, ⟂ outcome). `fp` is the operation fingerprint — a per-message HMAC over the
  canonical body, minted through `Ripht\Native\Fingerprint` (CONTRACT.md § Operation fingerprint); a
  wire that cannot be authenticated throws at project-time. The API caps are `list<Capability>` but the
  **wire `caps` is `list<string>`** — each is minted to its token by
  `Wire::capabilityToken(Capability): string` (`FQCN::CaseName`, from `->name`), then the token strings
  are **sorted** so the MAC body is a stable function of the capability SET. The MAC authenticates that
  `list<string>`.
- `Registry::declare(class-string, list<Capability> $grantedCaps)` ·
  `Registry::rehydrate(array): object` — the rebuilt object, or a `Refused(class, reason)` (also an
  object; the return type is `object` because PHP forbids `object|<class>` — branch on `instanceof
  Refused`). Gate order, every gate before any construction: fingerprint verify
  (`fingerprint_invalid` / `fingerprint_unavailable` / `fingerprint_uncanonicalizable`) → version skew →
  undeclared → ungranted → missing → not-projectable → `rehydrate_failed`. Allowlist = capability gate;
  an undeclared wire class never autoloads. Each failure → `Refused` (a value; never instantiate, never
  throw). **The cap check is STRING-LEVEL:**
  each granted `Capability` is serialized to its token (same `Wire::capabilityToken`) and each wire token
  is compared as an OPAQUE STRING — a Capability is NEVER instantiated from a wire token (no
  `constant()`/reflection/`from()`), and caps are never stored on the rebuilt object, so an unknown or
  forged token fails closed (`ungranted`).
- **Forward note — `->name` is refactoring-visible and that is fine intra-fork.** The token
  is `FQCN::CaseName` (minted from `->name`), so an IDE rename-symbol on a capability case silently
  changes a SECURITY token (app-version skew). Fine while both sides are the SAME `current_exe` across a
  fork — same enum, same names. **Deferred promotion trigger:** IF cross-version wire persistence is ever
  added (stored/queued wires, remote spawn to a DIFFERENT binary, persisted grants), promote to
  `Capability::wireToken(): string` on the interface, DEFAULTING to `$this::class . '::' . $this->name` —
  which lets a consumer who needs a frozen cross-version token override it explicitly, decoupled from both
  the case name and any backing value, while keeping pure-enum generality. The `->name` derivation IS
  exactly that default, so it composes forward with no rework. (No backed `->value` is required; a pure
  enum has none, which is why the token is `->name`, not `->value`.)

## Cross-process execution (real fork — CPU/fault isolation)

Distinct from `Cpu::burn` and `Offload::call` (Rust work on a thread). Runs a serializable unit in a sibling
PROCESS and returns its outcome as a `Completion` (classified exactly like an in-process one) — this is
the honest home for running a PHP unit off the carrier:

- `Runnable extends Projectable` — the unit of cross-process work: a `__invoke(Context): mixed` that also
  projects (a closure can't cross a fork, so it's a Projectable, not a callable).
- ~~**The child is a FRESH re-exec'd sibling** (no `pcntl_fork`, no parent heap; Linux and macOS only —
  see `CONTRACT.md` § Rust-owned forking). It has
  nothing from the parent, so it re-runs a DECLARED composition root to rebuild its world: set
  `Runtime(?string $comprootClass)` to a re-locatable `Ripht\Contract\Comproot` class-string. The child
  autoloads it, calls `$comproot($reproducingFacts, $crossed)` → the far `Env`, and reads the far allowlist
  off the same comproot when it implements `Ripht\Contract\RegistryProvider` (without it → empty registry →
  every crossing `Refused`, a safe closed default). `ReproducingFacts` = host facts + the injected
  `config_snapshot`; it structurally EXCLUDES process identity (`IdentityFacts`, with `ForkRole`
  `Root`/`ForkedChild`), so base `Env` reproduces.~~ — superseded 2026-09-29, see [§ Apps and boot files](#apps-and-boot-files)
- **The child is a FRESH re-exec'd sibling** (no `pcntl_fork`, no parent heap; Linux, macOS, and
  Windows — see `CONTRACT.md` § Rust-owned forking). It has nothing from the parent, so it boots the app it was
  spawned for from that app's boot file: the file returns a `Ripht\App` whose `registry` is the far
  allowlist and whose `env` builds the far env from a `Boot` (host facts + that app's config slice) and
  the crossed overrides. `Boot` has no process-identity field, so the env reproduces (§ Apps and boot files).
- ~~`Context::runProcess(Runnable $work, list<Projectable> $cross = []): Completion|Refused` — project →
  spawn a fresh re-exec'd child → rebuild the far `Env` via the comproot → rehydrate `$work` (Registry-
  gated, allowlist-before-instantiate) → invoke under the far `Env` → project the `Completion` back; or
  `Refused` when a class is unlisted/non-autoloadable or a NAMED `$cross` value can't cross.~~ — superseded 2026-09-29, see [§ Apps and boot files](#apps-and-boot-files)
- `Context::runProcess(Runnable $work, list<Projectable> $cross = [], string $app = 'main'): Completion|Refused`
  — refuse `unknown_app` parent-side when the Runtime declares no app named `$app` → project → spawn a
  fresh re-exec'd child → load that app's boot file → build the far env with `App::$env` → rehydrate
  `$work` (gated by that app's `Registry`, allowlist-before-instantiate) → invoke under the far env →
  project the `Completion` back; or `Refused` when the boot file refuses, a class is
  unlisted/non-autoloadable, or a NAMED `$cross` value can't cross. The init frame carries only `$app`'s
  config slice and secret keys. `$cross` names
  what crosses EXPLICITLY at the call (each a `Projectable` + Registry-allowlisted — a runtime override
  reaches the far subtree this way; `carried()` NEVER auto-crosses a fork). The calling fiber parks;
  cancellation-aware (a deadline kills + reaps the child).
- `Context::parallelProcess(list<Runnable> $works, list<Projectable> $cross = [], ?int $maxInFlight = null, string $app = 'main'): list<Completion|Refused>`
  — every work crosses into the declared app `$app`
  — throws `LogicException` outside a scheduled fiber (as `parallel` does) — run N Runnables across
  sibling processes concurrently, each in its own supervised child context, and return the FLAT
  results. `$maxInFlight` (> 0) bounds how many children run at once, as in `parallel`: each finishing
  work launches the next; null or ≤ 0 launches every work at once. Each element IS the raw `runProcess` return (a `Completion` or `Refused`, NOT wrapped in a
  `parallel`-style `Completed`) when its work's frame completed, or that frame's own `Cancelled` /
  `Threw` / `HostFault` when it did not. Cancellable by the caller's scope: a cancel or deadline kills and
  reaps every in-flight child, and its slot settles `Cancelled`; a work still waiting for a slot never
  forks and settles `Cancelled` too. A job that fails inside its child is a
  returned completion and cancels nothing; a parent-side slot defect (a projection throw → `Threw`, or a
  `HostFault`) cancels the live and waiting siblings as `Cancelled(SiblingFault)`, as `parallel` does. Prefer this over
  `parallel([fn($c) => $c->runProcess($a)])` for a cross-process batch — it removes the `->value->value`
  double-unwrap (read `$r->ok` / `$r->value()` directly, after an `instanceof Refused` check on the union).
  - **Only a named, autoloadable, allowlisted class crosses.** An inline/anonymous `Runnable` (or `$cross`
    value) has no resolvable class-string for the child's autoloader → `Refused` at projection. Refusal
    splits by knowability: an undeclared `$app` or a `crossesFork()`-false `$cross` value → parent-side,
    before the spawn; an unlisted class → child-side, where the app's boot file builds the allowlist
    (~~after the comproot rebuilds the allowlist~~ — superseded 2026-09-29, see [§ Apps and boot files](#apps-and-boot-files)).
  - **Refusal placement + fork-safety marker `ScopeCarrier::crossesFork(): bool`** is the consumer's intent
    marker; the real gate is Projectable + Registry.
- ~~A runProcess unit's RETURN crosses the fork back, so it must be **wire-safe** (a Projectable or
  scalar/array), same as its ctor Args — a non-projectable object return can't cross (a spawned child
  replies `HostFault('return_not_wire_safe')`).~~ — superseded 2026-09-29 (v1.16) by
  [the wire-safe data rule](#wire-safe-return): a `Projectable` or other plain object return no longer crosses.
- <a id="wire-safe-return"></a>**A runProcess unit's RETURN must be wire-safe data** (v1.16). A value is wire-safe when, recursively,
  it is `null`, a `bool`, an `int`, a finite `float`, a `string`, a `BackedEnum` (crosses as its value),
  an `array` or `\stdClass` whose values are all wire-safe (a `\stdClass` crosses as an array), or a
  `JsonSerializable` whose `jsonSerialize()` result is wire-safe (crosses as that result). Every string, array key and `\stdClass`
  property name must be valid UTF-8 (v1.18): JSON carries text only. Anything else —
  a closure, generator, `WeakMap`, resource, pure enum, `INF`/`NAN`, any other object including a
  `Projectable` or a plain object with public properties, a `jsonSerialize()` that throws, or nesting past
  512 levels — settles as `HostFault('return_not_wire_safe')` on both paths, never as an empty or partial
  value. A unit returning a plain object returns its fields (`get_object_vars`) or implements
  `JsonSerializable`. The init side refuses the same values earlier: `Wire::project` throws on a ctor arg
  that is not a scalar, null, or array of those, before anything crosses.
- **Floats keep their type across a crossing** (v1.15). The init and reply bodies are encoded with
  `JSON_PRESERVE_ZERO_FRACTION`: a unit returning `2.0` or `-0.0` gets back float `2.0` / `-0.0`, not
  int `2` / `0`, and a work's float field `-0.0` reaches the far unit as `-0.0` (its fingerprint was
  minted over that float, so an int `0` would refuse as `fingerprint_invalid`). `ProcessCodec::PROTOCOL`
  is unchanged: the decoder reads bodies with and without the fraction alike.
- ~~**Deterministic in-process crossing.** Under a deterministic `Runtime`, `runProcess` runs the same
  logical crossing on the current scheduler as a coroutine — project → v7 codec round-trip → fingerprint
  verify → Registry allowlist → comproot-built far `Env` → run — through the shared `Runtime\ForkCore`
  the spawned child also calls, skipping only the OS spawn. A forged fingerprint or an unlisted class
  refuses in-process exactly as in a spawned child.~~ — superseded 2026-09-29, see [§ Apps and boot files](#apps-and-boot-files)
- **Deterministic in-process crossing.** Under a deterministic `Runtime`, `runProcess` runs the same
  logical crossing on the current scheduler as a coroutine — project → fork body codec round-trip →
  boot-file load → fingerprint verify → Registry allowlist → far env from `App::$env` → run — through the
  shared `Runtime\ForkCore` the spawned child also calls, skipping only the OS spawn. A forged fingerprint
  or an unlisted class refuses in-process exactly as in a spawned child. Each boot file is evaluated once
  per app per process here too (the same per-realpath cache), so the far unit shares the parent's static
  state: this path proves the wiring, and isolation is proven only by real crossings and
  `Testing\Apps::assertReproducible`.
  - **The reply crosses through the same codec as a real child** (v1.14). The far unit's settled
    `Completion|Refused` is encoded with the child's own `ProcessCodec::encodeCompletion` /
    `encodeRefused` and decoded with `ProcessCodec::decodeReply`, so a deterministic crossing returns
    what a spawned child would: a backed enum case as its value, a `JsonSerializable` as its serialized
    form, a non-wire-safe return as `HostFault('return_not_wire_safe')`. The reply's identity and timing
    are the parent's, as for a real child. `tests/crossing_fidelity.php` holds both paths to one result.
- **A crossing child starts with the host's INI and identity** (v1.27). The child is a re-exec'd process, so
  it used to start with Ripht's defaults whatever the host configured: a host's `auto_prepend_file`,
  `memory_limit`, `display_errors` and `PHP_BINARY` did not reach it. The Rust preamble now carries, from the
  `SapiConfig` the host passed to `EngineProcess::start`: every INI entry (the defaults and the host's, in
  order), `ignore_php_ini`, `ignore_cwd_ini`, `ini_path` (so a `php.ini` the host loads, the child loads),
  and the identity strings `executable_location` (`PHP_BINARY`), `pretty_name` (`phpinfo()`'s Server API)
  and `server_software`. `ini_get` and `PHP_BINARY` in the child answer what they answer in the host,
  with two exceptions that depend on the child's own file system view at boot. The child's `PHP_BINARY`
  can differ from the host's, or be `""`, when the `executable_location` path resolves differently, or not
  at all, when the child starts than it did when the host started (PHP defines the constant only for a path
  it can resolve and execute, and stores the resolved path): a symlink retargeted gives the child the new
  path, a symlink deleted or the file made non-executable gives `""`. Replacing the executable at the same
  path keeps parity.
  A relative `auto_prepend_file` is resolved by the child against its working directory, which is
  the parent's working directory at spawn time, and by `include_path`; a parent that `chdir`s after start
  makes it fail in the child (exit 255, see below). A host sets absolute paths for `executable_location`
  and `auto_prepend_file` when it starts, or keeps its working directory fixed.
  Not inherited: a value a script changed at run time with `ini_set` (request state, not host policy), the
  SAPI name (a child is always `cli`), and the tracing and `fastcgi_finish_request` settings.
  - **`max_execution_time`:** the child's startup value is the host's when the host set one, otherwise `0`.
    A CLI request overrides `max_execution_time` to `0` for its own run (with `html_errors=0`,
    `implicit_flush=1` and `output_buffering=0`) in host and child alike, so the effective limit is `0`
    either way and the host's value is visible only as the global value (`ini_get_all()`). A host cannot
    give a CLI request a time limit through its INI.
  - **`auto_prepend_file`:** PHP runs it only around a primary script and a child boots inline code, so the
    child asks the engine for `ini_get('auto_prepend_file')` and `require`s a non-empty value first, before
    the autoload file. It therefore runs whether the value came from a host entry or from a `php.ini`, and a
    virtual name is required as a name, so the host's compile hook resolves it (a host that sets a virtual
    name installs that hook in `main` before `EngineProcess::enter`, which a child re-runs).
    `auto_append_file` is not replayed. A prepend PHP cannot open, or that throws, is fatal in the child
    as for a primary script: it exits 255 before `ForkChild::main`, sends no reply frame, and the parent's
    channel reads end-of-file with the error on the child's stderr. A prepend that calls `exit(n)` ends the
    child with `n` and no reply.
  - **Bound:** the INI section (entries plus the four strings) is at most 2 KiB encoded. A larger one makes
    `EngineProcess::start` (when a fork boot is set) or `EngineProcess::fork_boot` (when the engine config
    is already recorded) fail with `fork_ini_bound`, so a host learns at startup. An entry PHP cannot hold
    (an embedded NUL or newline, a bad key) ends the child with status 98 before it runs PHP.
  - **Breaking only for a host that relied on children ignoring its INI** (for instance an
    `auto_prepend_file` that must not run in a child, or a `memory_limit` that must not apply there): such a
    host sets those entries per child through its boot file instead. The preamble layout is version 2. A
    child is the parent's executable re-run by path, so parent and child normally speak the same layout;
    when a long-running parent's binary was replaced on disk by a build with another layout, the new child
    exits 98 before its engine starts with a typed preamble refusal on its stderr (for example
    `preamble version N unsupported`, or `preamble body length N refused` for a frame of another
    length), and the parent's channel reads end-of-file.
- Reserved: a durable pre-forked worker pool over this.

## Apps and boot files

An app is a boot file: a PHP file that returns a `Ripht\App`. A Runtime declares its apps once, at the
root; a crossing names the app it runs in.

```php
$runtime = new Runtime(apps: new Apps(
    main:    new AppEntry(__DIR__ . '/boot/main.php',    config: $mainConfig),
    indexer: new AppEntry(__DIR__ . '/boot/indexer.php', config: $indexerConfig, secretKeys: ['search_token']),
));
$ctx->runProcess(new Reindex($ids), app: 'indexer');   // default app: 'main'
```

- **`Ripht\App`** (`final readonly`) — `Registry $registry` (the app's crossing allowlist) and
  `\Closure(Boot, ?list<object>): mixed $env` (builds the value a scope of the app carries, from a `Boot`
  and the crossed overrides, `null` when nothing crossed). `env` runs for the root and for every crossing
  and must be a pure function of its two inputs.
- **`Ripht\Boot`** (`final readonly`) — `buildFingerprint`, `cwd`, `envVars` (minus the fork-reserved
  vars), `config` (the app's config slice), `os`, `arch`. Identical in the root and in a fresh child of the
  same binary; no process-identity field. Every field but `config` reproduces only while the process does
  not `putenv()`/`chdir()` after boot. Built by `Runtime\FactsBuilder::build(array $config): Boot`.
- **`Ripht\Apps`** (`final readonly`) — an immutable name → `AppEntry` map, built with named arguments.
  A name follows the extension-name grammar (1–64 bytes of `[a-z0-9_-]`, first a lowercase letter), and
  an app named `main` is required; `Apps::single(AppEntry)` names its entry `main`. `get(string): ?AppEntry`,
  `names(): list<string>`, `Apps::MAIN`. `Apps::isName(string): bool` checks the grammar, and
  `Apps::bootedAs(string $name, AppEntry)` declares one entry under `$name` and as `main`, the apps a
  crossing child declares (v1.28); it throws `BootRefused(app_name_invalid)` for a name that breaks the grammar.
- **`Ripht\AppEntry`** (`final readonly`) — `path` (the boot file, `realpath`'d at construction),
  `array $config` (that app's config slice) and `list<string> $secretKeys` (that app's redaction manifest).
  A crossing carries this slice and nothing from any other app, so an `indexer` child cannot see `main`'s
  config. The config must be [wire-safe data](#wire-safe-return) (v1.17); anything else throws
  `BootRefused(config_not_data)` at construction, whose message names the resolved path and no config value.
- **Evaluated at most once per process.** `Runtime\BootFile::load(string $path, Boot $boot): App|Refused`
  (internal) caches by real path, so two spellings of one file share one evaluation, and it keeps the
  outcome whatever it was. That holds for the root boot, every in-process crossing, a second Runtime, and
  the deterministic runtime (once per app per process there too); a spawned child evaluates its own copy
  once and boots exactly one app. The cache is unbounded by design, one entry per distinct boot file:
  eviction would evaluate a file twice. It is process-wide static state because it mirrors PHP's
  process-wide class table: a second evaluation would redeclare the file's classes, so the engine
  leaves no other owner (v1.35).
- **The file's scope.** A boot file runs in its own scope with one variable, `$boot` (the `Boot` of the
  load that evaluates it). It may require other files, and it may read `$boot` — a host library's boot
  file can read the app's own boot file path from `$boot->config`, require it, and return the `App` it
  builds. Only the returned `App` is the contract. What a file reads from `$boot` at evaluation stays fixed
  for the process; config meant to vary per crossing belongs in `App::$env`.
- **Refusals.** Far side, as `Refused` values with class `''`: `boot_missing` · `boot_invalid` (returned
  something other than an `App`) · `boot_failed` (threw; never evaluated again) · `boot_reentered` (loaded
  itself while evaluating). Parent side: `unknown_app` (no declared app by that name, or no apps at all),
  checked before any other check or spawn. At the root, the same boot failures throw
  **`Ripht\BootRefused`** (a `RuntimeException`; `reason`, `path`), as do an `AppEntry` for a missing file
  (`boot_missing`) or with a config that is not wire-safe data (`config_not_data`), a bad app name
  (`app_name_invalid`), and an `Apps` without `main` (`app_main_missing`).
- **`Registry::manifest(): array<class-string, list<string>>`** — the declared classes and their granted
  capability tokens, sorted; two registries that allow the same things compare equal.
- **No leak, and what enforces it.** Parent heap → child: structural (a crossing is a fresh process that
  receives only projected wires). One app's config or secrets → another: per-app slices (above). One app →
  another inside one child: structural (each crossing is its own process, booting one app). A child
  declares the one app it was booted from, with that app's config slice, under the name its crossing
  used and as `main`, so inside a child `main` means that app, not the root's `main`. A unit running there
  may cross again, into a grandchild booting the same app, and reaches no other app: any other name is
  `unknown_app`. The child boots the app once, inside the crossing, so its env runs once per crossing,
  and a far-side boot failure stays a `Refused` value (an env that throws, `HostFault("child_boot_failed:
  <message>")`) (v1.28). That holds for a spawned child; a deterministic in-process crossing runs on the
  caller's scope and sees the caller's apps. Boot file →
  ambient state: `Testing\Apps::assertReproducible` (§ Testing), run per app in CI. A static-analysis rule
  that forbids static-property and global writes in boot files (for example a mago lint) complements it;
  it is recommended for consumers, and Ripht does not enforce it.

## Channel — bounded fiber-to-fiber streaming (no native)

`Channel<T>`: `send(T)` (parks on full — backpressure), `offer(T): bool` (NON-blocking try-send: enqueue
and return true, else false when full or closed; never parks, never throws), `receive(): T` (parks on
empty; `ChannelClosed` when closed+drained), `close()`, `closeWith(T $last): bool` (v1.34, below), `isClosed()`.

- ~~**Created bound to a context:** `Context::channel(int $capacity): Channel` — the governing context's
  cancel releases every fiber parked on it (a connection's channel bound to the connection scope, an SSE
  stream's to the request scope). This is where cancellation-awareness gets its owner.~~ — superseded
  2026-10-05 (v1.32) by [the ownership row below](#channel-ownership).
- <a id="channel-ownership"></a>**Owned by the context that made it** (v1.32): `Context::channel(int $capacity): Channel`.
  A channel belongs to the context that made it and is closed when that context ends; a fiber parked on it
  is released by that close or by its own context's cancel. "Ends" is the context's reap: a framed context
  (`spawn`, `parallel`, `shielded`) when its frame settles, a bare scope (`child`, `withCarried`,
  `withDeadline`, `withProgress`) when the scope that derived it reaps, the root in `reapAsRoot` after
  the loop. The close runs after the context's `onReap` hooks, so a hook can still flush through the
  channel. After it a parked receiver gets `ChannelClosed` once the buffer is drained, a parked or later
  `send` throws `SendOnClosed`, and `offer` returns false; a peer released this way is never reported as
  `HostFault('deadlock')`. Make a channel on the scope that should own its lifetime (a connection's on
  the connection scope, an SSE stream's on the request scope). The context holds its channels weakly
  (`\WeakMap`): a channel dropped before the reap leaves nothing behind, so a long-lived context (a
  session, a server root) does not grow with the channels it made and dropped. Measured
  (`bin/ripht`, PHP 8.5, best of 5, load average 15): creating a channel costs about 85 ns more with the
  registration (117 ms vs 201 ms per 10^6), and closing 10k live channels at a reap takes 0.9 ms.
  **Breaking** for a consumer that reads or writes a channel after the context that made it ended: make
  it on a longer-lived scope.
- <a id="channel-close-with"></a>**Close with a final value** (v1.34): `closeWith(T $last): bool` closes the
  channel and leaves `$last` for the readers: they drain the buffer, then receive `$last` exactly once, then get
  `ChannelClosed`. `$last` does not count against the capacity, so it is delivered where `offer` would drop a
  value into a full or capacity-0 channel. A receiver parked on the empty channel takes `$last` at once, and
  any other parked receiver gets `ChannelClosed`; `select` yields `$last` as a ready value, then the closed
  state. Parked senders get `SendOnClosed` and `offer` returns false, as after `close()`. The first close wins:
  `closeWith` returns false and changes nothing when the channel is already closed, by `close()`, an earlier
  `closeWith`, or its owner's reap. Because that reap closes the context's channels after its `onReap`
  hooks, a hook's `closeWith` is the close the readers see (`tests/channel_close_with.php`). Adding the
  method to `Ripht\Contract\Channel` is breaking for any other implementer of that interface.
- **Fan-in:** `Context::select(Channel ...$channels): SelectResult` — await the first ready channel;
  `SelectResult{channel, value, closed}`. Cancellation-aware. (Agent turns over many streams, a server
  across connections, worker result channels.)
- **Same-scheduler only.** In-memory FIFO buffer + fiber park/resume (no native): a
  capacity-0 channel rendezvouses; `send` on a closed channel and a parked sender woken by `close` throw
  `SendOnClosed` (extends `ChannelClosed`); `close` is idempotent and drains buffered values before
  `receive` throws. An all-blocked cycle nothing can wake settles as `HostFault('deadlock')`, never a
  hang. A channel spanning a `runProcess` fork is RESERVED (it would need a socketpair transport).

## Config — root boot, secret keys, redaction

- ~~**Root boot.** With `$comprootClass` set, `Runtime::run` mirrors a fork child at the ROOT: it requires
  `$autoloadPath`, builds `ReproducingFacts` through the one shared `Runtime\FactsBuilder`
  (`$configSnapshot` as `config`, the fork-reserved env vars stripped from `envVars`), invokes the
  comproot for the base `Env`, and runs `$main` under a scope carrying it. Root facts and fork facts are
  identical by construction. With no comproot, `$main` runs bare and `carried()` is `null`; a comproot
  with no autoload path, or a class that is not a `Comproot`, is a boot error.~~ — superseded 2026-09-29, see [§ Apps and boot files](#apps-and-boot-files)
- ~~**`$secretKeys`** is a PARALLEL redaction manifest naming the top-level config keys whose values are
  secret. It is threaded onto every scope and crosses BESIDE `config_snapshot` in the fork init frame,
  but it is never a `ReproducingFacts` field — the comproot never reads it.~~ — superseded 2026-09-29, see [§ Apps and boot files](#apps-and-boot-files)
- **Root boot.** With `apps` declared, `Runtime::run` boots `main` at the ROOT exactly as a crossing boots
  its app: it builds a `Boot` through the one shared `Runtime\FactsBuilder` (`main`'s config slice as
  `config`, the fork-reserved env vars stripped from `envVars`), loads the boot file, calls `App::$env` with
  no crossed overrides, and runs `$main` under a scope carrying the result. Root `Boot` and crossing `Boot`
  are identical by construction. With no apps, `$main` runs bare and `carried()` is `null`. A boot file
  that is missing, returns no `App`, throws, or loads itself throws `Ripht\BootRefused` (§ Apps and boot
  files).
- **`AppEntry::$secretKeys`** is a PARALLEL redaction manifest naming the top-level keys of that app's
  config slice whose values are secret. It crosses BESIDE `config_snapshot` in the fork init frame (only
  for the app being crossed into), but it is never a `Boot` field — the env never reads it.
- **`Ripht\Config\Redact::apply(array $config, list<string> $secretKeys): array`** — pure: masks each
  listed top-level key with `Redact::MASK` (`'[redacted]'`), keeps every other value and the key order. A
  trace, teardown-fault report, or config dump calls it before the snapshot leaves the process.
- **Dumps mask config** (v1.20). `var_dump` / `print_r` of an `AppEntry` or `Boot` (or anything holding one,
  such as a `Context`) show every config key and replace every value with `'[redacted]'`, nested arrays
  included; their constructors mark the config (and `AppEntry::$secretKeys`) `#[\SensitiveParameter]`, so a stack
  trace carries a `SensitiveParameterValue`. Limit: `json_encode`, `serialize` and `var_export` ignore
  `__debugInfo`, and a direct property read returns the real config.
- **Context dumps hide closures** (v1.21). `var_dump` / `print_r` of a `Context` show the `onReap` hooks as a
  count, `onScopeDerived` / `onTeardownFault` / the progress sink as whether each is set, the parent as its
  object id, and the scheduler as its class name; no closure (and so no object a closure binds) appears. The
  carried value and the `Apps` appear as themselves, so their own `__debugInfo` applies.
- **The resolver is consumer code.** Layering, interpolation, and file loading live in the app
  (`examples/config_resolution.php` is the reference); ripht-php takes only the resolved snapshot.

## Std streams · Duplex

- `Ripht\Std::in()/out()/err(): int` — the process standard streams as opaque reactor handles for `Io`
  (non-blocking, backpressured, parking the fiber). Each is dup'd once per request by the floor, which
  keeps it; the same handle is returned until it is closed or the request ends, and the next call after
  either dups afresh (v1.35). PHP keeps no copy, so fetch the handle once per write loop; each call asks
  the floor (measured on a release build: 20 ns per fetch from a PHP-side cache before v1.35, 315 ns per
  fetch from the floor, against about 790 ns for one 13-byte `Io::write`). Which descriptor each host
  puts on fd 0/1/2 is in CONTRACT.md § std streaming.
- `Ripht\Duplex::open(Context $context, string $endpoint, Policy $policy): Duplex` — a persistent
  bidirectional PHP↔Rust channel to a NAMED endpoint, owned by one spawned loop fiber bound to
  `$context` (it cannot outlive its scope). `onEvent(\Closure $handler)` registers the inbound consumer
  (events buffered before it are flushed to it) · `onClose(\Closure $restore)` the observable close hook ·
  `emit(string $commandBody)` · `close()` (idempotent) · `finish(float $timeoutSeconds = 2.0)` — the
  graceful half-close: later emits throw `Ripht\Duplex\EmitOnClosed`, every accepted frame is written, the write
  side shuts, inbound keeps flowing until the endpoint's EOF, and the caller parks until teardown. It
  throws `ReactorFault('duplex_finish_timeout')` when the bound expires (the channel is closed), and on
  an already-closed channel it returns at once; a refused half-close closes the channel and is rethrown.
  `flush(float $timeoutSeconds = 2.0)` parks until every accepted outbound byte is written, then returns
  with the channel open; with nothing pending and every accepted byte written it returns at once (closed
  channel included). It throws `ReactorFault('duplex_flush_timeout')` at the bound (the channel stays
  open) and `ReactorFault('duplex_closed')` when the channel is closed, or tears down, with that output
  unwritten, and after a cancellation's drain discarded accepted output (though nothing is pending
  then; `close()` keeps unwritten output pending, so it falls under the first case); a cancel on the
  caller's scope propagates; from the channel's own inbound handler it throws `LogicException`.
  Both methods validate and resolve their timeout before checking whether the current channel state
  would return immediately, so an invalid or overflowing timeout is always refused with `ClockRefused`.
  `emit()` also throws `EmitOnClosed` after `close()` or cancellation begins. The typed failure keeps
  the existing `Duplex::emit after finish` and `Duplex::emit on a closed channel` messages.
  A cancel or deadline on the caller's scope or on the channel's owning scope closes gracefully: pending
  output is dropped, the write side shuts, and the endpoint's EOF is awaited for at most 1.5 s in a scope
  the cancellation cannot reach; then the channel tears down and the original cancellation propagates
  (`finish` rethrows it). `close()` is immediate and never waits on the endpoint. **Cost:** a cancelled
  or deadlined scope that owns open duplexes settles up to 1.5 s later, once, with all of its duplexes
  draining concurrently. The close hook fires exactly once on every path. `Duplex\Policy::coalesceLatest(int
  $inboundCapacity = 256, bool $mac = false)` drops stale outbound and never blocks;
  `Policy::lossless(int $outboundCapacity = 64, int $inboundCapacity = 256, bool $mac = false)` is a
  bounded FIFO that parks `emit` when full. Inbound is ALWAYS
  lossless-bounded. No head-of-line blocking between the two streams (CONTRACT.md § duplex).
- `holdTime(bool $holds): void` (v1.23) — whether the channel's parked loop holds the deterministic
  clock. A channel that never calls it holds the clock with no limit, as before. `false` releases it
  while the endpoint owes PHP nothing: with nothing readable and every parked handle released, the
  deterministic loop advances to its next timer. `true` holds it explicitly: the loop waits for input,
  and after `Runtime(heldClockLimit: …)` real seconds without any the loop resumes with
  `ReactorFault('duplex held the virtual clock for N s without input')` and the channel tears down.
  On a released channel `finish()` and `flush()` hold the clock while they wait on the endpoint and
  release it again when they return, so their bounds never expire on a deadline the clock jumped to.
  Teardown drops the setting. No effect under the real clock (CONTRACT.md § duplex, Virtual clock).
- `closedBy(): ?\Throwable` (v1.23) — the throwable that ended the channel's loop and tore it down: the
  held-clock `ReactorFault` above, an inbound handler's throw, or a reactor refusal such as
  `inbound_overflow`. Null while the channel is up and after a clean `close()`, `finish()`, endpoint
  EOF, or cancellation. It is set before teardown, so the close hook can read it, and it is a value:
  nothing rethrows it.
- `takeClosedBy(): ?\Throwable` (v1.38) — after teardown and the close hook finish, return that same
  original throwable (or `null` after a clean end) and clear the Duplex's reference. `closedBy()` keeps
  returning the same object until this call and returns `null` afterward. Calling it before teardown
  completes, including from the close hook, throws `LogicException`. Teardown also releases the event
  handler, close hook, loop fiber/context, drain shield, timer scopes, and owning Context reference.
- An inbound handler that THROWS tears the whole duplex down (both streams, the handle, the endpoint's
  EOF). Resilience to a bad frame is the consumer handler's job: recover inside it, let only
  unrecoverable state escape.
- `Duplex` and `Net` may throw `Ripht\Native\ReactorFault` — a host/infrastructure refusal (e.g.
  `duplex_open: unknown_endpoint`, `inbound_overflow`, `duplex_finish_timeout`, `duplex_flush_timeout`,
  `duplex_closed`). Supervision maps it to a `HostFault` completion,
  never a unit-body `Threw`; a caller outside supervision may catch it.

## Memory

- `Ripht\Memory::snapshot(): Ripht\Memory\Snapshot` — one reading of the process's memory, in bytes.
  `Snapshot` fields (`private(set)`): `heapUsed` (`memory_get_usage()`), `heapReserved`
  (`memory_get_usage(true)`), `heapPeakUsed`, `heapPeakReserved` (the `memory_get_peak_usage()` pair),
  and `?int rss`, `?int peakRss` — the resident set size of the whole process and its peak, from the
  `ripht_process_memory` native (CONTRACT.md § process memory). `rss`/`peakRss` are null on a host
  without that native or when the kernel read fails; `peakRss` is at least `rss`. A native refusal
  other than `rss_unavailable` throws `Ripht\Native\ReactorFault`.
- `Snapshot` also carries `?int rustUsed`, `?int rustAllocations`, `?int rustAllocatedTotal` (constructor
  defaults `null`) — the Rust heap: bytes and allocations not yet freed, and bytes handed out since process
  start (never decreasing, so at least `rustUsed`). They are null unless the host binary installs Ripht's
  `CountingAllocator`; `bin/ripht` does. PHP's heap and C libraries' `malloc` stay outside them.
- **Reserved is not separable.** `heapReserved` counts every 2 MiB chunk the Zend heap holds, live or
  cached for reuse, plus huge blocks. A drop in `heapUsed` need not show there, and `gc_mem_caches()`
  may keep an emptied chunk cached again, so `heapReserved` need not drop after it either.
- **Chunk-level facts are not exposed.** How many chunks are live and how many cached is private to the
  Zend allocator (compile-flag-dependent offsets in `struct _zend_mm_heap`); reading it would need an
  allocator Ripht owns.

## Testing

Testing needs no framework: the seams production uses ARE the test surface.

- **Deterministic runtime.** `Runtime::deterministic(float $heldClockLimit = 10.0, int $wallFromNs = 0)` (or
  `new Runtime(deterministic: true, …)`) runs a virtual clock advanced to the next timer, so ordering and
  timing reproduce (a parked duplex holds it unless released, `Duplex::holdTime`); `Scheduler::isDeterministic()`
  reports the mode. It runs `runProcess` in-process (§ Cross-process execution) and closes `Net::connect`
  (§ Transparent primitives).
- **Virtual wall epoch** (v1.30). `Scheduler::wallNs(): int` is `now() + $wallFromNs`: the nanoseconds the
  virtual wall clock has run, starting at the epoch the runtime was built with (`Runtime::deterministic(wallFromNs:
  N)`, default 0) and moving only with virtual time. A consumer reads `Scheduler::current()->wallNs()`
  where it would read the system's wall clock. It throws `ClockRefused` on a real-time scheduler, whose wall
  clock is the system's, and when `now() + $wallFromNs` would exceed `PHP_INT_MAX` (refused, never promoted to
  a float; `now() == PHP_INT_MAX - $wallFromNs` is still read). `Runtime::deterministic()` and the `Runtime`
  constructor refuse a negative `$wallFromNs` with `ClockRefused`, as they refuse a bad `$heldClockLimit`.
  A deterministic in-process crossing runs on the same scheduler, so the far unit
  reads the same epoch and the same instant as its caller; nothing is carried.
- **Diagnostic readings** (v1.36). `Context::diagnostics()` reads one subtree ([§ Execution](#diagnostics)).
  `Scheduler::current()->diagnostics(): Ripht\Runtime\RunDiagnostics` reads the whole run, whatever
  context `$main` received (a boot file included). `RunDiagnostics` is `final readonly` with six `int`
  fields: `liveBindings` (every live fiber-local record in the run, bound or not) and `wakes` (every wake
  counted under the Runtime's root context), which equal the root context's `diagnostics()`; then the
  event-loop facts, which cannot be attributed to a unit (one wait or poll serves every parked fiber):
  `waits` (turns the loop waited with nothing ready: a reactor poll, a sleep, or a virtual-clock jump; a
  hold adds the turn it blocks in and one per event that ends it), `unboundedPolls` and `boundedPolls`
  (reactor polls without and with a timeout, a zero timeout included), and `longestPollBoundNs`. Every
  count runs from the scheduler's start; a test reads two snapshots and subtracts. For tests and
  diagnostics, not a metrics API. These replace `Scheduler::liveBindings()`, `waits()` and `pollCounts()`, which are removed.
- **Fakes through the carrier.** Build the `Env` with the fake in place and hand it to a scope with
  `withCarried($fakeEnv)` (~~or a test `Comproot` over a test `configSnapshot`~~ — superseded 2026-09-29, see [§ Apps and boot files](#apps-and-boot-files) — or a
  test boot file whose env reads a test config slice); the unit resolves it at dispatch exactly as in
  production.
- **`Ripht\Testing\Apps::assertReproducible(Apps $apps, string $name, Boot $boot): void`** — the
  no-leak check for one app, run in CI outside any running `Runtime` (it spawns its own processes). It
  boots the app in two fresh processes from the same `Boot` and compares the registry manifest
  (`Registry::manifest()`) and the env value, projected to plain data (every property, closures by
  declaration site and captured variables); any ambient read — the clock, a global, host state outside
  the `Boot` — shows up as a difference. One process then builds the env `Testing\Apps::BUILDS` (5) more
  times and requires every static property of the classes the boot loaded, the `$GLOBALS` keys, and
  `memory_get_usage()` (within `Testing\Probe::MEMORY_BOUND`, 64 KiB) to stay put. It throws
  `Ripht\Testing\NotReproducible` (a `LogicException`) whose `subject` names what differed or grew:
  `registry.…` or `env.…` (the path of the first difference), `Class::$property`, `$GLOBALS[…]`, `memory`,
  or `boot` when the file refused in the fresh process.
- **`Ripht\Testing\Outcome`** — thin assertions over a settled `Completion`: `assertOk`, `value`,
  `assertThrew(?class-string)`, `assertCancelled(?CancelCause)`, `assertHostFault`. Each throws a
  `LogicException` naming the expected and actual outcome.

## Named boundary decisions

- **Redaction of `Threw.message` across a crossing:** local crossings (fork / socketpair, same host,
  same user) are **trusted** — ripht-php carries the message verbatim and does NOT redact (redaction is
  policy). **Redaction is a consumer-egress concern** (when the consumer logs/stores/error-tracks). A
  crossing over an untrusted/remote wire revisits this decision at that boundary.
- **Redaction of `Threw.frames` across a crossing:** identical decision, same axis as `Threw.message`. The
  mechanism NEVER redacts frames; it captures `{file, line, function}` at the catch (throw site first, then
  `getTrace()` outward, capped at `Threw::MAX_FRAMES`) and carries them verbatim across a trusted local
  crossing. **Frames carry no values, only code locations** — the field mapper selects `file`/`line`/
  `function` explicitly and DROPS `getTrace()`'s `args`/`object`, so no argument value, secret, or payload
  ever rides in a frame. The consumer's egress tier for frames is therefore filesystem-layout/structure
  disclosure only, strictly LOWER than `Threw.message` (which can carry interpolated secret values). The
  consumer masks file paths at its own egress if its policy requires it.
- **Catch vs classify:** ripht-php catches (scheduler safety + cross-process) and surfaces the 4-case
  `Completion`; the consumer classifies `Threw` into its own model and escalates `HostFault`.
- **`HostFault` never enters a finish** — it's infrastructure, routed to supervision.
- **`carried()` stays dispatch-edge-only; `Local` keys are ambient but capability-scoped.** The carried
  scope value is still read once at dispatch through the consumer's factory, never inside a unit body.
  `Ripht\Local` is the ambient channel, by design, for code that cannot take a parameter — and it is
  scoped by capability: only code holding the typed key object reads it. No string names, no registry,
  no enumeration, no userland static; the storage lives in the scheduler, keyed by fiber.
