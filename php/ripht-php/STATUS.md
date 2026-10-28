# ripht-php build status

> **Superseded 2026-09-28:** the sandbox host (`ripht-php-host`: `run_php`, `smoke`, the `stage_*.rs` gates) is retired. The native floor lives in `crates/ripht`, the package is `php/ripht-php`, and every stage and example runs through `composer test` (`tests/run.php`) after `cargo xtask php-runtime`. The `cargo test --test stage_*` proofs below are the historical record; see [`CONTRACT.md`](CONTRACT.md) and [`SURFACE.md`](SURFACE.md) for the current contracts.

Per-stage progress against the plan (C0–C8), then Channel/examples (C9/C10), the Fixed-Findings round, then
the v1.7 extended program (P5/P3/P1/P4 + Testing/Config/backlog + teardown-fault).

## v1.7 extended program — done (2026-09-28, SURFACE v1.7)

The owner-directed program on top of the ratified v1.6 surface: the capability-model rework (#5), `Unwind`
(#3), Rust-owned forking (#1), the operation fingerprint (#7), then the Testing→Config→backlog sequence and
the teardown-fault debt. Each phase was design-reviewed before build and gate-verified in source by the
framework session; each shipped its own stage gate through the Phase-T testing seams. All green (PHPStan max
@ 8.4 cache-cleared · clippy -D warnings · fmt · the stage suite + examples), each commit scoped to
`ripht-php/`. These gates run at the `-p ripht-php-host` PACKAGE scope: the `--workspace` gate in the
C0–C8 rounds below predates the in-progress external console crate now sharing this workspace, so a
workspace-wide run is contended by that external state, not by this library — the package scope is the
honest measure of this library's state (see `VERDICT.txt`).

| Phase | What | State | Proof |
|---|---|---|---|
| #5 | Context authority-only: opaque `carried()`/`withCarried()` carrier, `Registry` on `Runtime` (immutable-inherited), `onScopeDerived` | ✅ done | `c11`–`c12`; commit `256e012` |
| #3 | `Ripht\Unwind` → `Completed` (early return, children awaited) | ✅ done | `c11_unwind`; `256e012` |
| #1 | Rust-owned forking: `ripht_process_run` re-exec sibling; v7 init/reply + reap; `Comproot`/`ReproducingFacts` | ✅ done | `c55_runprocess` (real spawn); `256e012` |
| #7 | Operation fingerprint: per-message HMAC-SHA256 MAC over the injective canonical wire body, verify-before-construct | ✅ done | `c13_fingerprint` (tamper/forge/replay); `256e012` |
| T | Testing foundation: `Capability` iface, `ForkCore`, in-process fork test mode, closed-by-default guard, `Testing\Outcome` | ✅ done | `c14_testing`; commit `2a4f938` |
| C1 | Config root-boot: `Runtime` builds the base `Env` via `FactsBuilder`; `env`→`envVars` | ✅ done | `c15_config_root_boot` (root≡fork facts); `0cfdc97` |
| C2 | `secretKeys` redaction manifest + `Config\Redact` + runnable resolver example | ✅ done | `c16_config_secrets`; `23ef32c` |
| B1 (#9) | `ripht_std_stream` — stdin/out/err as non-blocking reactor handles; `Ripht\Std` | ✅ done | `c17_std_streaming` (real-pipe backpressure); `92112e6`/`9e803be` |
| B2 (#2) | `ripht_duplex_open` — persistent bidirectional PHP↔Rust channel; `Ripht\Duplex` single-owner loop; `Channel::offer` | ✅ done | `c18_duplex` (no-HOL, no-busy-wake, coalesce, observable close); `8fd9322` |
| B3 (#4) | `Threw` captured `file:line` `frames` (args-dropped, capped, cross the wire) | ✅ done | `c19_threw_trace`; `2c15514` |
| B4 (#10) | Scope progress: `withProgress`/`report`/`observed`, `Ripht\Progress`, report never blocks | ✅ done | `c20_progress` (fan-in demux, no-HOL liveness); `e4018bd` |
| B5 (#6) | Capabilities typed `list<Capability>`; wire stays `list<string>` tokens; string-level gate, no enum-from-wire | ✅ done | `c21_caps_enums` (forged-token-under-valid-MAC → ungranted); `03dbdaa` |
| D | Teardown-fault sink: `Runtime(?\Closure $onTeardownFault)` records a throwing `onReap` fault as `FaultSnapshot` | ✅ done | `c22_teardown_fault`; `a7fa9e5` |

Native floor 17→22 (added `process_run`, `fingerprint_mint`/`verify`, `std_stream`, `duplex_open`). Two
live-reference leaks closed in the teardown-fault phase (a live `\Throwable` → `FaultSnapshot`, a live
mid-teardown `Context` → an `spl_object_id` discriminator). Push stays gated on the owner's explicit consent.

---

## Fixed-Findings round — done (2026-09-27, SURFACE v1.6)

The Full Implementation Review's six Important findings + minors/style + the owner's refinements, all
landed and green (PHPStan level max @ 8.4 · clippy · fmt · full stage suite + examples):

- **Cancel-safety (I1/I2):** `runProcess` and `Cpu::run` now clean up on cancel — `try/finally` closes the
  reactor handle, and `runProcess` `SIGKILL`s + reaps its child (no leaked fd, no zombie, no orphan). New
  `c8_cancel_cleanup` gate proves kill-and-reap + a black-hole connect deadline settling `Cancelled`.
- **Non-blocking connect (I4):** `Net::connect` is non-blocking + deadline-cancellable (park-on-writable +
  `ripht_net_connect_result` SO_ERROR check); a black-holed connect settles `Cancelled`, not a ~75s hang.
  17 natives now (added `ripht_net_connect_result`).
- **SIGPIPE hardening (I3):** offload/socket writes use `send`+`MSG_NOSIGNAL` / `SO_NOSIGPIPE` — a
  closed-peer write can't kill the process.
- **Rust hygiene:** avoidable `unsafe` removed (M1), offload write scoped to its own `unsafe` (M2), stale
  `native.rs` header rewritten (M4), `run_child` EINTR/trim fixed (M6), cross-fork invariant documented.
- **Completion property surface (owner):** `$status` enum + `$ok/$failed/$cancelled/$threw/$hostFaulted`
  hooks + `$durationNs` + `value()`/`valueOr()`; marks are properties (pass-through methods gone).
- **`parallelProcess` (owner):** flat `list<Completion|Refused>` — the `->value->value` double-unwrap is gone.
- **API robustness (owner):** `Io::writeAll`/`readAll`/`readExactly`, `Clock::now`/`elapsedNs`/`elapsed`;
  SocketTransport adopts them. New `c10_io_robustness` gate (2 MiB backpressure round-trip byte-exact).
- **Style/docs:** strict comments (all `//` → `/** */`), F2 constructor-per-line, "jev" dropped from
  general docblocks, CONTRACT refusal-shape/versioned-claim/native-header corrected, `Io::accept` marked
  RESERVED, the timer-only `usleep` marked interim (first consumer of the reserved Unified-wait native).
- **Deferred (recorded, not this round):** tests are verified by EXECUTION (the Rust stage gates), not
  static-analyzed — a deliberate scope choice, noted in `php/phpstan.neon`. The framework design backlog
  (#1 Rust-owned forking … ripht-php-console) stays future work; `Cancelled` British spelling kept
  (ratified surface name).

---

Per-stage progress against the plan (C0–C8). Each stage is green before the next.

| Stage | What | State | Proof |
|---|---|---|---|
| C0 | Skeleton + frozen `ripht_*` native contract; sandbox host | ✅ done | `cargo build` + `smoke` (15 natives present) |
| C0.5 | SURFACE contract published + `Ripht\Contract\*` interfaces | ✅ done | `php/tests/c05_contract.php` loads every symbol; SURFACE.md v1.1 ratified |
| C1 | Scheduler engine + nursery, no await | ✅ done | `cargo test --test stage_c1_scheduler` + `c1_scheduler.php` all cases; PHPStan max clean |
| C2 | Transparent `Io`/`Cpu`/`Time` primitives | ✅ done | `cargo test --test stage_c2_primitives` + `c2_primitives.php`; PHPStan max clean (native stubs via `scanFiles`) |
| C3 | Supervision Context + 4-case Completion + cancel-as-event | ✅ done | `cargo test --test stage_c3_supervision` + `c3_supervision.php`; PHPStan max clean |
| ~~C4~~ | ~~Hierarchical capability-carry~~ | ~~✅ done~~ | ~~`cargo test --test stage_c4_capabilities` + `c4_capabilities.php`; PHPStan max clean~~ |
| C5 | Wire/Registry carrier, any Projectable | ✅ done | ~~`cargo test --test stage_c5_carrier` +~~ `c5_carrier.php` (real fork); PHPStan max clean |
| C5.5 | `Context::runProcess` (cross-process execution) | ✅ done | ~~`cargo test --test stage_c55_runprocess` +~~ `c55_runprocess.php` (real fork); PHPStan max clean |
| — | *Superseded 2026-09-28:* the C4 capability model (`provide`/`get`/`need`/`bindVerb`) was replaced by the opaque `carried()`/`withCarried()` carrier ([#5](#v17-extended-program--done-2026-09-28-surface-v17)); the C5/C5.5 Rust gates are retired and both scripts run through `composer test` | — | `tests/run.php` |
| C6 | Cancellable Transport on `ripht_net_connect` | ✅ done | `cargo test --test stage_c6_transport` + `c6_transport.php` (local fixture); PHPStan max clean |
| C7 | Plain-PHP generality example + opt-in Revolt interop | ✅ done | `cargo test --test stage_c7_generality` + `c7_generality.php` + `examples/plain_app.php`; PHPStan max clean |
| C8 | Ratify proven surface + hand off + P1 native swap | ✅ done | SURFACE v1.4 proven (C1–C7) + ratified; `VERDICT.txt` + `README.md`; P1 swap recorded |
| C9 | Channel / select streaming (same-scheduler) | ✅ done | `cargo test --test stage_c9_channel` + `c9_channel.php` (8 cases); PHPStan max @ 8.4 clean |
| — | Example suite (7 examples, no framework) | ✅ done | `cargo test --test stage_examples`; PHPStan max clean; `composer -d php run example:<name>` |

## C1 — proven (2026-09-27)

Straight-line PHP (no `async`/`await`/`Future`) runs N fibers concurrently on the Ripht reactor:

- **Concurrency:** three 20ms `Time::sleep` works finish in ~one delay, not the sum (`< 45ms`).
- **Threw:** a throwing work becomes a `Threw` completion — never crashes the scheduler.
- **Bounded concurrency:** `maxInFlight=1` runs the same three serially (`> 50ms`).
- **Deterministic mode:** `Runtime::deterministic()` fires timers by due order, reproducibly (`b,c,a`).
- **Structured close:** a bare `spawn` is awaited at the context's close — no orphan fiber.

Gate: `cargo fmt --all --check` · `cargo clippy --workspace --all-targets --all-features -- -D warnings`
· PHPStan `level: max` clean · `cargo test --test stage_c1_scheduler -- --test-threads=1`.

Surface refinement folded in this stage: SURFACE.md **v1.1** pins `provide()` as mutate-in-place and
`get()` resolution as concrete-class-key-then-`instanceof` (no pre-keyed interfaces). Raised by the
framework session, applied in `Runtime\Context`.

## C2 — proven (2026-09-27)

Transparent primitives, straight-line PHP, no await:

- **`Io::read` parks on a real socket:** one fiber parks in `Io::read`, another writes 13 bytes after a
  10ms delay, the reader wakes with the exact bytes (`hello-reactor`). Park-on-readable end to end.
- **`Cpu::run` offloads OFF the carrier:** a 300M-unit Rust offload parks its fiber while a concurrent
  ticker completes all 5 of its 1ms sleeps (`ticks === 5`) — proving the CPU work left the carrier and
  the scheduler kept serving timers (no stall).

Structure: `Native\Reactor` is the sole native-touching boundary (raises `ReactorFault` on refusal, for
C3 to map to `HostFault`); the Scheduler owns the reactor + fd parks and blocks in `ripht_fd_poll`
(bounded by the soonest timer) so timers and fds share one wait. Parks are interruptible by construction
(resume goes through the scheduler) so C3's cancel-as-event needs no park reshape.

Surface refinement folded in: SURFACE.md **v1.2** — `Cpu::run(int $workUnits): void`, callable overload
dropped (a PHP closure can't run off the carrier in non-ZTS; off-carrier PHP is `runProcess`). Raised by
the framework session; the silent-inline behavior would have frozen the runtime under an offload name.

PHPStan sees the `ripht_*` natives via `php/stubs/ripht-natives.php` (`scanFiles`), typed to their exact
return shapes; the stub is never autoloaded or executed.

`Io::accept` is staged to the network-listener native (C6). `Net::connect` lands at C6.

## C3 — proven (2026-09-27)

Supervision: every work settles as one of the four raw `Completion` cases; cancel is an event, not a flag:

- **HostFault ≠ Threw:** a reactor refusal (`Io::read` on an invalid handle → `ReactorFault`) surfaces as
  `HostFault`; a unit-body `throw` surfaces as `Threw`. Distinct, so the consumer routes host failure to
  supervision and never into a finish.
- **Deadline releases a parked fiber:** a 1s `Time::sleep` under a 20ms deadline wakes at ~20ms as
  `Cancelled(Deadline)` — measured `< 500ms`, no hang.
- **Fault-in-parallel cancels siblings:** the throwing work is `Threw`, the parked 1s sleeper releases as
  `Cancelled(SiblingFault)` — proving cancel-as-event reaches a fiber parked deep in a primitive.
- **`onReap` LIFO + un-skippable + sees completion:** two hooks run last-registered-first on the throw
  path and receive the raw `Threw`.
- **Marks:** every `Completion` carries monotonic `startedNs`/`endedNs`.

Mechanism: each work-fiber is bound to its `Context` in the Scheduler (`SplObjectStorage`); when nothing
is ready, the loop first releases any parked fiber whose context is cancelled by resuming it with a
`CancelSignal` the park re-throws, then blocks until the soonest wake — a timer due OR a parked context's
deadline (so a deadline on an fd-parked fiber still fires). `CancelCause` = Deadline / ParentCancel /
SiblingFault / Explicit, resolved up the chain. `ReactorFault` → `HostFault`; any other throw → `Threw`.
Every non-success exit cancels + awaits the work's own subtree (no live child left behind). Identity stays
null until the projection carrier (C5).

## C4 — proven (2026-09-27)

> *Superseded 2026-09-28:* this section describes the C4 `provide`/`get`/`need`/`bindVerb` model, replaced by the opaque `carried()`/`withCarried()` carrier — see [#5](#v17-extended-program--done-2026-09-28-surface-v17) and [`SURFACE.md`](SURFACE.md).

~~Hierarchical, subtree-scoped capability carry — the terse-verb enabler, at the mechanism level:~~

- ~~**Up-chain resolution:** a capability provided on the root resolves inside a helper handed a `child()` via `need()`.~~
- ~~**Subtree-only override:** the child provides its own; `need()` on the child returns the override, `need()` on the root is unaffected — and a child's provide never leaks upward.~~
- ~~**`bindVerb` root-PFA:** a verb bound on a context arrives with its capability pre-resolved; the caller passes only the real argument, zero `get()`. Bound on root → root's; bound on the overriding child → the child's.~~
- ~~**`has()` / `need()`:** `has()` is false for an absent capability; `need()` throws `CapabilityMissing`.~~

~~Resolution is by concrete-class key then `instanceof` (SURFACE v1.1), so a role interface resolves precisely and an incidental shared marker can't clobber.~~

## C5 — proven (2026-09-27)

The projection carrier crosses ANY Projectable across a real boundary; gating is refusal-as-value:

- **Real process boundary:** a parent projects a `Point(11,31)`, a `pcntl_fork`ed child rehydrates it
  through its own `Registry` over a socket pair, and returns the rebuilt identity + `11+31=42`. Identity
  survives the crossing; the far side computed on real rehydrated state.
- **Round-trip by name:** a declared Projectable rehydrates by constructor-arg name; derived identity
  (hash of class + args, ⟂ outcome) survives.
- **Refusal-as-value:** undeclared class → `Refused(undeclared)`; ungranted capability →
  `Refused(ungranted)` (granting it lets it rehydrate); version skew → `Refused(version_skew)`. Never a
  throw, never an instantiation.
- **IdentityKeyed** supplies its own key; a **non-wire-safe** ctor arg (a nested object) **throws at
  project-time**, deliberately — never a silent dead reference.

Security property (affirmed by the framework review): `rehydrate` gates in order version → undeclared →
ungranted → missing → not-projectable → construct, checking the allowlist BEFORE `class_exists`, so a
hostile wire class name never autoloads. `rehydrate` returns `object` (PHP forbids `object|<class>`; a
`Refused` is an object — branch on `instanceof`). Wire is non-recursive in v1: a nested Projectable/VO
decomposes to scalars/arrays or is carried by id. SURFACE **v1.3**.

## C5.5 — proven (2026-09-27)

Real cross-process execution — the honest home for off-carrier PHP:

- **A Runnable runs in a real sibling process:** `runProcess(new Adder(20,22))` returns `Completed`, value
  `sum=42`, and the far-side `pid` differs from the parent — a genuinely separate process.
- **A throw crosses back:** `Threw(RuntimeException)` with `provenance.crossed_process = true`.
- **Ungranted → Refused, never ran:** an undeclared Runnable returns `Refused(undeclared)`; `__invoke` is
  never called (the gate is far-side, before invocation).
- **The calling fiber PARKS:** a 30ms far-side unit runs while a concurrent ticker completes all 5 of its
  1ms sleeps (`ticks === 5`) — the carrier was not blocked. The far-side unit used `Time::sleep` in its
  OWN `Runtime`, proving the child gets a full scheduler + context.

Mechanism: project the Runnable → fork → child rehydrates it through the context's `Registry` (gated) and
runs it in a fresh `Runtime` (so it gets a real scheduler + far context) → projects its `Completion` back
over a reactor socket pair → child hard-exits with `SIGKILL` (no engine shutdown in the fork). The parent
parks on the reply handle, so other fibers run meanwhile, then decodes the reply into a `Completion`
(stamping `crossed_process` on a `Threw`, and the Runnable's wire id as the completion identity) or a
`Refused`. Requires a `Registry` capability on the context.

## C6 — proven (2026-09-27)

A cancellable remote request over the reactor, against a local fixture (no live calls):

- **A fixture request returns:** `SocketTransport::request` connects (`ripht_net_connect`), writes `PING`,
  parks reading, and returns `PONG:PING` from a forked fixture TCP server.
- **A deadline cancels an in-flight request:** the fixture delays 300ms; under a 30ms deadline the parked
  read releases as `Cancelled(Deadline)` and the client aborts at ~30ms (measured `< 250ms`), not at the
  300ms response.

The `ripht_net_connect(host, port, tls)` native (added to the sandbox host this stage; P1 provides the
same) connects in Rust and returns an opaque reactor handle — no raw fd to PHP; arm/read/write/close
apply exactly like a socket-pair handle. `Net::connect` is the facade; `SocketTransport` (a
`Contract\Transport`) parks the read, so the C3 deadline machinery cancels it for free. TLS is not yet
supported (a refusal → `HostFault`). A real HTTP codec lives above this; the fixture exercises the
reactor mechanics without a live call.

## C7 — proven (2026-09-27)

Generality + interop:

- **Plain-PHP app, no framework:** `examples/plain_app.php` fetches four sources concurrently (I/O latency
  parks the fiber), CPU-processes each off the carrier, and aggregates — straight-line, no async/await, no
  Unit/outcome/finish. Four 20ms fetches finish in `< 60ms` (not the 80ms serial sum): transparent
  scheduling proven on an app with no framework. Aggregate length `19`.
- **Opt-in Revolt interop:** `Ripht\Interop\Revolt::run($fn)` runs an Amp coroutine (using `Amp\delay`) to
  completion and returns its result — an existing Amp library runs in a ripht process.

The core has NO `async`/`await`/`Amp`/`Revolt` anywhere except `src/Interop/` (verified). The interop is a
bridge, not the app surface: it runs Amp on Revolt's own loop; unifying that loop with the ripht reactor
so foreign sockets poll on ripht needs a `ripht_fd_register(existing_fd)` native (reserved).

## C8 — done (2026-09-27)

Ratify + hand off:

- **SURFACE.md v1.4 is proven end-to-end** — every interface was exercised by a green stage (C1–C7). Four
  review-driven refinements were folded back during implementation (v1.1 provide-semantics, v1.2 Cpu,
  v1.3 rehydrate/wire-safe, v1.4 runProcess bootstrap), each co-ratified with the framework session.
- **Handoff artifacts:** `VERDICT.txt` (per-stage proof + honest boundary), `README.md` (front door),
  this `STATUS.md`, and the two contracts.
- **P1 native-swap path** (in `VERDICT.txt` + `CONTRACT.md`): the sandbox host registers the 16 `ripht_*`
  functions today; ripht/P1 registers the same set, the host is deleted, and NOTHING in `php/src`
  changes (the library touches natives only through `Ripht\Native\Reactor`).
- **PHP floor lowered to 8.4** (owner-requested): `composer.json` is `>=8.4`, and PHPStan runs with
  `phpVersion: 80400` — clean, so `src` + `examples` use no 8.5-only feature. The library runs on the
  8.5 engine but no longer requires it; the 8.6 spine consumes it on the wider range (PFA/pipes stay at
  the consumer call site, never in this surface).

## Control-flow / result system — resolved: consumer-owned, no ripht-php change (2026-09-27)

The owner asked for a cohesive control-flow layer with map/mapFailure conveniences (explicitly **not
"monadic mush"**). The mechanism-vs-policy question is decided: it is **policy, owned by the framework
session, built in the spine** — `Completion` here stays a raw marker + 4 variants, unchanged.

- Predicates (`ok`/`failed`) = classification = the consumer's Frame OVER the raw `Completion`, never
  methods on the `Completion` value.
- Multi-item + aggregate predicates = the consumer's finishes (partition/converge) over `list<Completion>`.
- `map`/`mapFailure` = an opt-in consumer convenience, one-level, non-monadic-mush.

No boundary move, so no both-sides ratification needed. If the framework ever wants something ON
`Completion`, that returns as a SURFACE change for ratification — the default is to keep the value raw.
This preserves the founding principle: the mechanism catches, the consumer classifies.

## C9 — proven (2026-09-27)

`Channel` / `select` — the streaming primitive, same-scheduler, no native (SURFACE v1.5):

- **Backpressure + FIFO:** a capacity-1 channel parks a fast producer between sends until the consumer
  drains; order preserved (`A,B,C`).
- **Rendezvous:** a capacity-0 channel hands a value straight from sender to receiver.
- **Fan-out:** one producer, three consumers — every value consumed once (`1..6 = 21`).
- **`select` fan-in:** pull from whichever of two channels is ready, dropping each as it closes.
- **`close`:** drains buffered values, THEN `receive` throws `ChannelClosed`; `send` on a closed channel
  throws `SendOnClosed`; idempotent.
- **Cancellation:** a fiber parked in `receive` under a deadline releases as `Cancelled(Deadline)`.
- **Deadlock:** an all-blocked cycle nothing can wake settles as `HostFault('deadlock')`, never a hang.

Mechanism: a third scheduler park class (`blocked`, an `SplObjectStorage` of `fiber → cancel-cleanup`),
folded into `wakeCancelled`, `nextWakeNs`, and the run-loop predicate (`parkedCount`). Delivery skips a
cancelled waiter (leaving it for `wakeCancelled`), resume payloads are marker objects (`Delivered` /
`Closed`), and a truly unwakeable set is resumed with a `SchedulerFault('deadlock')` that `runFramed`
maps to `HostFault`. `join`/`parallel` parents stay bare suspends (transitively tracked), never in
`blocked`.

## Example suite — proven (2026-09-27)

Seven runnable examples with no framework cover the whole surface (`cargo test --test stage_examples`; each
also `composer -d php run example:<name>`):

- `plain_app` — concurrent I/O + CPU pipeline (transparent scheduling).
- `streaming` — `Channel` backpressure + `select` fan-in.
- `worker_pool` — `runProcess` across processes + `Registry` gate + far-side `bootstrap` capability.
- `supervision` — the 4-case `Completion` + deadline/sibling-fault cancel + `onReap`, branched as a
  consumer would.
- `capabilities` — hierarchical `provide`/`get`/`need` + subtree override + `bindVerb`.
- `remote_call` — `SocketTransport` against a local fixture + deadline client-abort.
- `interop` — the opt-in `Ripht\Interop\Revolt` bridge running an Amp coroutine.

## Honest boundary (unchanged from the plan)

Natives are sandbox-hosted in this crate until ripht/P1 registers `ripht_*` for real (zero PHP change).
Transport is fixture-only. Revolt interop is opt-in and NOT the app surface.
