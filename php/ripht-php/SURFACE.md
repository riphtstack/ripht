# ripht-php SURFACE contract — v1.7 (ratified 2026-09-28, both sides; later changes ratified by both)

> v1.7 (2026-09-28): the ambient capability locator is REMOVED — `Context::provide`/`get`/
> `has`/`need`/`bindVerb`, the `$provided` bag, and `CapabilityMissing` are gone (fix-forward, no shim).
> They are superseded by an OPAQUE-CARRIER model: `Context::carried(): mixed` (nearest-ancestor
> resolution) + `Context::withCarried(mixed): Context` (derive a child scope carrying a replacement).
> Core never types/keys/inspects the payload; the consumer owns the typed `Env` shape and binds typed
> dependencies from `carried()` AT DISPATCH through its own explicit factory (never `carried()` in a unit
> body). Hierarchical override is preserved (a child scope shadows its parent for its subtree only), and
> each `withCarried` fires a consumer-subscribed `onScopeDerived(parent, child)` hook (wired via the
> `Runtime` constructor) so derivations are traceable. `Registry` moves off the capability bag onto
> `Runtime(?Registry $registry = null)` — a core input, inherited IMMUTABLE down the chain (a child can
> never widen the process-crossing allowlist). **Rust-owned forking (#1):** `runProcess`/`parallelProcess`
> DROP the closure `$bootstrap` and gain `list<Projectable> $cross = []` — a fork now SPAWNS a fresh
> re-exec'd sibling (no `pcntl_fork`, no parent heap, cross-platform), so what crosses is NAMED explicitly
> at the call (Projectable + Registry-allowlisted); the child re-runs a declared `Comproot` (a re-locatable
> class-string on `Runtime(?string $comprootClass)`) to rebuild the far `Env` from `ReproducingFacts`
> (host facts, config-snapshot injected, identity structurally excluded), merging the crossed overrides.
> New `Contract` types: `Comproot`, `ReproducingFacts`/`IdentityFacts`, `ScopeCarrier` (`crossesFork()`),
> `RegistryProvider` (the far allowlist source), `ForkRole`. Native surface: `ripht_process_run(): {handle,
> pid}` (Rust owns spawn+fd; PHP owns the v7-framed init/reply protocol + park + reap), plus the operation
> fingerprint (P4 #7) `ripht_fingerprint_mint(canonical_body): {fp}` / `ripht_fingerprint_verify(canonical_body,
> fp): {ok}` (Rust holds only the per-install secret + HMAC-SHA256 primitive; touched only through the
> `Ripht\Native\Fingerprint` adapter — `Wire::project` mints, `Registry::rehydrate` verifies first). **Also:**
> `Ripht\Unwind` — `throw new Unwind($v)` settles a work `Completed($v)` (early return, caught before
> `Throwable`, children awaited); `Completion` gains `err(): string` + `errOr(mixed): mixed` (per-variant
> failure message, the outcome-axis mirror of `value()`/`valueOr()`; `valueOr`/`errOr` eval a callable
> default lazily); and `onReap` now fires on a DERIVED scope node (`child`/`withCarried`/`withDeadline`),
> cascaded LIFO when its creating scope reaps (was silently dropped). Owner-directed #5+#3+#1; designed with
> the framework session, verified by C1–C12 + examples green.
> **Testing foundation:** `Ripht\Contract\Capability` (`extends \UnitEnum`) for typed grants; a shared
> `ForkCore` crossing-core (real spawn AND in-process both call it); an in-process fork TEST mode
> (`runProcess` in deterministic mode round-trips the FULL v7 codec through `ForkCore` as a coroutine — real
> `Wire`/`Registry`/fingerprint/`Comproot`, no OS spawn); a closed-by-default guard (`Net::connect` faults in
> deterministic mode); `Ripht\Testing\Outcome` assert helper; `Scheduler::isDeterministic()`. The override IS
> the test seam (`withCarried` a fake, the same call production uses). **Config (two-layer, root-boot):** the
> ROOT now boots the carried `Env` — `Runtime(?string $comprootClass, array $configSnapshot, ?string
> $autoloadPath)` assembles `ReproducingFacts` via the one `FactsBuilder` and runs `$main` under the
> comproot-built base `Env` (mirrors the fork path; no comproot → bare root; `ReproducingFacts.env`→`envVars`).
> `secretKeys: list<string>` is a PARALLEL redaction manifest (`Runtime`, crosses beside `config_snapshot`,
> never a facts field) + `Ripht\Config\Redact::apply`; the resolver is a consumer callable (a `ripht-config`
> lib extracted only at rule-of-3), never in ripht-php. **Core-floor natives (#9, #2):** `ripht_std_stream(int
> which): {ok, handle}` (stdin/stdout/stderr as non-blocking reactor handles; `Ripht\Std::in/out/err`) and
> `ripht_duplex_open(string endpoint): {ok, handle}` — a persistent bidirectional PHP↔Rust channel to a
> NAMED endpoint (`Ripht\Duplex`: single-owner loop, no head-of-line blocking, coalesce-latest-or-lossless
> outbound + lossless-bounded inbound, observable RAII close), with `Channel::offer(): bool` (non-blocking
> send). `Duplex` and `Net` may throw `Ripht\Native\ReactorFault` — a host/infrastructure refusal (e.g.
> `duplex_open: unknown_endpoint`, `inbound_overflow`), which supervision maps to a `HostFault` completion,
> never a unit-body `Threw`; a caller outside supervision may catch it. An inbound handler (`Duplex::onEvent`) that THROWS tears the whole duplex down — resilience to a
> bad frame is the consumer handler's job (recover inside it; let only unrecoverable state escape). Native floor 17→22 (`process_run`, `fingerprint_mint`/`verify`, `std_stream`, `duplex_open`).
> **`Threw` trace (#4):** gains captured `file:line` `frames` at the catch — field-selected `{file, line,
> function}`, `args`/`object` DROPPED (locations only, no value leak), capped at `MAX_FRAMES`, crossing the
> wire; redaction stays consumer-egress. **Scope progress (#10):** the scope's OUTPUT edge, dual to `carried`'s
> input edge — `Context::withProgress(Channel $sink): Context` + `report(mixed $body): void` (core stamps
> `spl_object_id` provenance) + `observed(): bool`, carrying `Ripht\Progress {int source, mixed body}`; a
> report NEVER blocks the work (drops when the sink is full — enabling observation cannot hang the observed).
> **Capabilities typed (#6):** the PHP API is `list<Capability>` (`HasCapabilities::requiredCapabilities`,
> `Registry::declare`); the WIRE stays `list<string>` `FQCN::CaseName` tokens so the fingerprint MAC body is
> UNMOVED; the far-side gate compares tokens as OPAQUE STRINGS (`Wire::capabilityToken` both sides) and NEVER
> instantiates a `Capability` from a wire token (allowlist-before-instantiate). **Teardown-fault sink:**
> `Runtime(?\Closure $onTeardownFault)` — a throwing `onReap` hook's fault is recorded as a
> `Ripht\Outcome\FaultSnapshot` value (frames args-dropped; the scope as an `spl_object_id`, never the live
> mid-teardown Context) instead of silently dropped; teardown still attempts every hook and never rethrows.
> Owner-directed extended backlog (Testing→Config→#9→#2→#4→#10→#6→teardown); each phase design-reviewed and
> gate-verified in source by the framework session. **v1.7 is proven end-to-end** by C1–C22 + c55 + examples.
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
ratify any change. **v1.7 is proven end-to-end** — every interface here was exercised by a green stage
(C1–C22 + c55) and the example suite; see `STATUS.md` / `VERDICT.txt`. The machine-checkable form is `php/src/Contract/*`; this doc is the authority for
intent + the named decisions. All PHP is **PHPStan level `max`** (`php/phpstan.neon`), `declare(strict_types=1)`.

## The separation (non-negotiable)

ripht-php is **mechanism only** and framework-agnostic. It contains **NO** `Unit`, outcome model
(`T|Err|Cancelled|Fault`), `Frame`, finishes, modules, composition root, jev-class, or terse verbs —
those are the consumer's. The admission test for anything here: *"would a non-Consumer PHP app on Ripht
also need this?"* The mechanism **catches**; the consumer **classifies**.

## Layering

```
consumers  →  ripht-php SURFACE (this file)  →  ripht_* native contract (CONTRACT.md)
                depend on the PHP surface only; never call natives
```

## Execution: Runtime · Context (nursery + supervision + scope carry)

- `Runtime::run(callable(Context $root): mixed $main): mixed` — boot the scheduler, make the root
  Context, run `$main` as the root fiber, drive to completion. A deterministic construction (virtual
  time + controllable ordering) exists for reproducible tests.
- `Runtime(bool $deterministic = false, ?Registry $registry = null, ?\Closure $onScopeDerived = null,
  ?\Closure $onTeardownFault = null)` — `$registry` is the process-crossing allowlist for `runProcess`
  (core input, seeded to the root Context, inherited immutable); `$onScopeDerived` is the consumer's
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
  outranks reporting a bug in the reporter, and there is no third level to escalate to). Null sink =
  the original silent-swallow behavior.
- **Work-callable signature (pinned):** `spawn`/`parallel` invoke work as **`$work($childContext)`** —
  the child Context is PASSED (authority-by-parameter at the spawn boundary; work never closes over it).
- `Context`:
  - `spawn(callable(Context): mixed): void` — fire a fiber BOUND to this context (nursery). No await.
  - `parallel(list<callable(Context): mixed>, ?int $maxInFlight = null): list<Completion>` — throws
    `LogicException` outside a scheduled fiber (as does `parallelProcess`, below) — concurrent,
    raw completions positional, cancelled backfilled, **never throws**; optional bounded concurrency.
  - `child(): Context` · `withDeadline(float): Context` (min-only) · `cancel()` · `cancelled(): bool` ·
    `remaining(): float`.
  - `onReap(callable): void` — LIFO, un-skippable, receives the raw `Completion`. Every hook is
    always attempted and a throwing hook is NEVER rethrown (teardown must complete); its throwable is
    now RECORDED to the Runtime's `onTeardownFault` sink instead of being silently dropped (was: lost
    at the mechanism level). Recording is observability only — it never alters teardown ordering or
    completion, and with no sink wired the throw is still swallowed exactly as before.
  - Scope carry (hierarchical, subtree-scoped, OPAQUE): `carried(): mixed` — the value carried on this
    scope, resolved from the nearest ancestor that set one (null if none) · `withCarried(mixed): Context`
    — derive a child scope carrying a replacement value (shadows this scope for its subtree only; this
    scope is untouched), firing `onScopeDerived`.
  - **The value is OPAQUE to core** — core never types, keys, or inspects it. The consumer owns its type
    (an `Env` struct is the idiom) and binds typed dependencies from it AT DISPATCH through its own
    explicit factory: `$c->spawn(fn (Context $ch) => Unit::fromEnv($ch->carried())->run($ch))`. A unit
    reads its own typed fields, NEVER `carried()` in its body — resolution happens at the dispatch edge,
    not by ambient lookup. A single sanctioned `Env::of(Context): Env` unwrap is the one place `carried()`
    is read (a consumer static-analysis rule enforces this; it is what keeps the model from decaying into
    the removed locator).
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
    worker PROCESS, so `report()` works within coroutines today; a work in a worker process reporting
    upward is a later transport hop. **Demux lifetime:** `spl_object_id` is recycled after a scope is
    freed, so `source` is unique only among CONCURRENTLY-LIVE scopes — a consumer ties per-source state
    to that source's scope completion or a recycled id will mis-map a later scope's updates.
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
  deep in a call tree without threading a return through every frame. It is caught BEFORE the generic
  `Throwable` (so it never reads as a fault), and the work's spawned children are still AWAITED (it is a
  success, not a cancel). The mechanism stays agnostic about what `$value` MEANS — the consumer classifies
  the resulting `Completed` (e.g. a framework's `Result::ok($value)`).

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
- `Threw(string $class, string $message, array{crossed_process?, contract_violation?} $provenance, …,
  list<array{file, line, function}> $frames = [])` — the UNIT BODY threw; provenance is raw data for the
  consumer's classifier, and `$frames` are the captured `file:line` backtrace frames taken AT THE CATCH
  (throw site first, then `getTrace()` outward, capped at `Threw::MAX_FRAMES = 50`). Optional/last, so the
  positional construction sites are unaffected. `$frames` cross a fork verbatim; they are raw data for the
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
  **throws** (at project-time, naming the offending arg) on anything else. **Wire is NON-RECURSIVE in
  v1**: it does not project a nested `Projectable` or value object, so a `Runnable`/`Projectable` carrying
  a rich VO (a jev `Decision`, a domain object) must decompose it to scalars/arrays or carry an id and
  re-resolve far-side — a deliberate decomposition, not a silent dead reference. (Recursive projection of
  a nested Projectable is a candidate for a later stage; left out of v1 to stay lean.)
- `Wire::project(Projectable): array` — versioned `{v, class, args-by-name, id, caps}` (identity minted
  from ctor args, ⟂ outcome). The API caps are `list<Capability>` but the **wire `caps` stays
  `list<string>`** — each is minted to its token by `Wire::capabilityToken(Capability): string`
  (`FQCN::CaseName`, from `->name`), then the token strings are **sorted** so the MAC body is a stable
  function of the capability SET. **The fingerprint boundary is unmoved**: the MAC still authenticates a
  `list<string>` and the Rust native is unchanged.
- `Registry::declare(class-string, list<Capability> $grantedCaps)` ·
  `Registry::rehydrate(array): object` — the rebuilt object, or a `Refused(class, reason)` (also an
  object; the return type is `object` because PHP forbids `object|<class>` — branch on `instanceof
  Refused`). Allowlist = capability gate; version skew / undeclared / missing / not-projectable /
  ungranted → `Refused` (a value; never instantiate, never throw). **The cap check is STRING-LEVEL:**
  each granted `Capability` is serialized to its token (same `Wire::capabilityToken`) and each wire token
  is compared as an OPAQUE STRING — a Capability is NEVER instantiated from a wire token (no
  `constant()`/reflection/`from()`), and caps are never stored on the rebuilt object, so an unknown or
  forged token fails closed (`ungranted`).
- **Forward note — `->name` is refactoring-visible and that is fine intra-fork, pre-launch.** The token
  is `FQCN::CaseName` (minted from `->name`), so an IDE rename-symbol on a capability case silently
  changes a SECURITY token (app-version skew). Fine while both sides are the SAME `current_exe` across a
  fork — same enum, same names. **Deferred promotion trigger:** IF cross-version wire persistence is ever
  added (stored/queued wires, remote spawn to a DIFFERENT binary, persisted grants), promote to
  `Capability::wireToken(): string` on the interface, DEFAULTING to `$this::class . '::' . $this->name` —
  which lets a consumer who needs a frozen cross-version token override it explicitly, decoupled from both
  the case name and any backing value, while keeping pure-enum generality. `->name`-now IS exactly that
  future default, so it composes forward with ZERO rework — not a stopgap. (No backed `->value` is
  required; a pure enum has none, which is why the token is `->name`, not `->value`.)

## Cross-process execution (real fork — CPU/fault isolation)

Distinct from `Cpu::run` (Rust work-unit offload on a thread). Runs a serializable unit in a sibling
PROCESS and returns its outcome as a `Completion` (classified exactly like an in-process one) — this is
the honest home for running a PHP unit off the carrier:

- `Runnable extends Projectable` — the unit of cross-process work: a `__invoke(Context): mixed` that also
  projects (a closure can't cross a fork, so it's a Projectable, not a callable).
- **The child is a FRESH re-exec'd sibling** (no `pcntl_fork`, no parent heap; cross-platform). It has
  nothing from the parent, so it re-runs a DECLARED composition root to rebuild its world: set
  `Runtime(?string $comprootClass)` to a re-locatable `Ripht\Contract\Comproot` class-string. The child
  autoloads it, calls `$comproot($reproducingFacts, $crossed)` → the far `Env`, and reads the far allowlist
  off the same comproot when it implements `Ripht\Contract\RegistryProvider` (without it → empty registry →
  every crossing `Refused`, a safe closed default). `ReproducingFacts` = host facts + the injected
  `config_snapshot`; it structurally EXCLUDES process identity (`IdentityFacts`), so base `Env` reproduces.
- `Context::runProcess(Runnable $work, list<Projectable> $cross = []): Completion|Refused` — project →
  spawn a fresh re-exec'd child → rebuild the far `Env` via the comproot → rehydrate `$work` (Registry-
  gated, allowlist-before-instantiate) → invoke under the far `Env` → project the `Completion` back; or
  `Refused` when a class is unlisted/non-autoloadable or a NAMED `$cross` value can't cross. `$cross` names
  what crosses EXPLICITLY at the call (each a `Projectable` + Registry-allowlisted — a runtime override
  reaches the far subtree this way; `carried()` NEVER auto-crosses a fork). The calling fiber parks;
  cancellation-aware (a deadline kills + reaps the child).
- `Context::parallelProcess(list<Runnable> $works, list<Projectable> $cross = []): list<Completion|Refused>`
  — throws `LogicException` outside a scheduled fiber (as `parallel` does) — run N Runnables across sibling processes concurrently and return the FLAT results (each element IS the
  raw `runProcess` return, NOT wrapped in a `parallel`-style `Completed`). Prefer this over
  `parallel([fn($c) => $c->runProcess($a)])` for a cross-process batch — it removes the `->value->value`
  double-unwrap (read `$r->ok` / `$r->value()` directly, after an `instanceof Refused` check on the union).
  - **Only a named, autoloadable, allowlisted class crosses.** An inline/anonymous `Runnable` (or `$cross`
    value) has no resolvable class-string for the child's autoloader → `Refused` at projection. Refusal
    splits by knowability: a `crossesFork()`-false `$cross` value → parent-side, before the spawn; an
    unlisted class → child-side, after the comproot rebuilds the allowlist.
  - **Refusal placement + fork-safety marker `ScopeCarrier::crossesFork(): bool`** is the consumer's intent
    marker; the real gate is Projectable + Registry.
- A runProcess unit's RETURN crosses the fork back, so it must be **wire-safe** (a Projectable or
  scalar/array), same as its ctor Args — a non-projectable object return can't cross. (This is what
  closes the "Decision-as-outcome crossing": a Projectable Decision returns cleanly as `Completed`.)
- Proven mechanism (MVP M4: a Projectable crossed a real fork, ran far-side, outcome projected back,
  capability-refusal-as-value, identity survived). Reserved: a durable pre-forked WorkerPool over this.

## Channel — bounded fiber-to-fiber streaming (no native)

`Channel<T>`: `send(T)` (parks on full — backpressure), `offer(T): bool` (NON-blocking try-send: enqueue
and return true, else false when full or closed; never parks, never throws), `receive(): T` (parks on
empty; `ChannelClosed` when closed+drained), `close()`, `isClosed()`.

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

## Ratification

**v1 — ratified 2026-09-27 by both sides** (ripht-php + the consumer consumer). Changes after v1 are
ratified by both sides. The impl stages (C1–C7) implement exactly these interfaces — nothing more.
