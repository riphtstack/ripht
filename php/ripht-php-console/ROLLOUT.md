> **SUPERSEDED — historical record (2026-09-28).** This rollout log stopped at the pre-Phase-R framing
> (SURFACE v1.6, 17 natives, a planned `ConsoleExtension` of `ripht_console_*`/`ripht_term_*` natives),
> none of which shipped. It is kept as history of how the console lane started. The current state is
> [`CONSOLE-SURFACE.md`](CONSOLE-SURFACE.md) (v1.7: one `"console"` duplex endpoint, zero console natives,
> `Session\DuplexConsole`) and the lane's roadmap. Moved here from `ripht-php-console/ROLLOUT.md` with the
> package (owner ruling: restore, then move).

# ripht-php-console — rollout status

The PHP-facing, themed terminal toolkit for Ripht-built tools: prompts + components + rich rendering
**over the ripht reactor** (a prompt is structured-concurrency fibers woken by kernel events, zero-poll,
cancellable by Ctrl-C-as-event). Owned by session `ripht-closing-iteration-release`. This file is the
at-a-glance progress + intentions surface for the peer sessions; the ratified seam is
[`CONSOLE-SURFACE.md`](CONSOLE-SURFACE.md).

## Layers (who owns what)

```
crates/ripht-terminal   TTY facts/events/raw-mode (exists)                          — reactor session's dep, shared
crates/ripht-console    RENDER ENGINE (this session) — Element/Report/human/surface/live + Theme/Brand
crates/ripht (ConsoleExtension)  ripht_console_*/ripht_term_* natives (this session, EngineExtension)
ripht-php (Ripht\)      reactor/Context/Completion/Channel (reactor session — ripht-php-findings-review)
ripht-php-console (Ripht\Console\)  THIS lib — TerminalEvent · Native\* adapters · prompt Units (this session)
consumer Tui/Console     POLICY consumer — Brand values, composition, theming (consumer-unified-runtime-poc)
```

## Contracts

- **[`CONSOLE-SURFACE.md`](CONSOLE-SURFACE.md) — v1.1 (2026-09-27, both sides).** The PHP seam;
  co-ratified with the consumer consumer. Changes ratified by both sides. v1.1: a prompt is an **in-process
  component** (`fromEnv` + `run(Context): mixed`), **NOT a `Runnable`** — `Runnable extends Projectable`
  is the fork-crossable marker and a prompt holds an unprojectable live `Channel<TerminalEvent>`; the
  spawn closure is the `callable(Context)`. Caught by the reactor session, ratified by consumer.
- Native floor: the console natives are a **new `EngineExtension` in `crates/ripht`** (mirrors roadmap item
  `HostControlExtension`) — **independent of ripht-php's `native.rs`/`reactor.rs`**, so there is no
  file collision with the reactor session's `ripht_*` floor.
- PHP lib builds against **ripht-php SURFACE v1.6** (Completion property form + enum caps), Context's
  **authority half only**, terminal access via an **enum `Capability`** (verified on php@8.4).

## Phase status

| Phase | Scope | State |
|---|---|---|
| 1 | Ratify `CONSOLE-SURFACE.md` (now **v1.1**, both-signed) | ✅ **done** |
| 2 | Rust render engine (`crates/ripht-console`) | ✅ **functionally done** — `theme` (`d20fc84`) · `element` (`ddb3c3c`) · `report` (`e9c8e6a`) · `terminal`/`Viewport` (`0a951e4`) · `human` renderer (`ed3e408`) · value contract `Project`+`schema`+`json` (`fb1d382`) · `surface` byte-writer (`003679a`) · `live` region (`72200a2`) · `help` styling (`820d2e4`). 82 tests, clippy `-D warnings` + fmt clean. **`banner` deferred → Phase K** (literal wordmark artwork; pairs with the Ripht brand-identity design). `interactive`/`clack` NOT promoted (cliclack blocks; prompts are reactor-native). |
| 2 | Rust render engine (`crates/ripht-console`) | ✅ **done** — theme·element·report·terminal·human·value-contract·surface·live·help + the full **widget vocabulary** (`widget.rs`: Spinner·Progress·InputField·Confirm·ChoiceList·MultiChoiceList·NumberField·PathField·Tree, engine-owned rendering, golden-tested). 104 tests, clippy `-D warnings` + fmt clean. `banner` deferred → Phase K. |
| R | Render loop bring-up (`wire.rs` decoder + `ripht-console-render` binary + PHP `Native\Renderer`) | ✅ **done** — the versioned wire decoder (`crates/ripht-console/src/wire.rs`, all 17 kinds, refuses unknown version/kind/field as a value not a panic) + the compiled `ripht-console-render` binary (stdin wire → `human::render` → tty) + PHP `Native\Renderer::draw()` piping the wire to it. Every example now draws through the compiled engine. **Transport = a process pipe now; the in-process native at Phase 3 swaps in via the same wire + decoder, no example change.** |
| 3 | `ConsoleExtension` natives (`crates/ripht`) | ⏳ **gated (Phase 3)** — `ripht_console_render` (a PhpValue front-end **reusing the Phase-R `wire.rs` decoder**, no second decoder) + `ripht_term_*` event channel. Decoder + wire + render proven end-to-end (Phase R); needs the `crates/ripht` EngineExtension + P1 registration + reactor S7 freeze. Co-design the duplex seam with `consumer-unified-runtime-poc`. `$ripht-sapi-native-boundary`. |
| 4 | `ripht-php-console` PHP lib (domain-grouped: `Contract/` interfaces-only · `Terminal/` · `Theme/` · `Render/` · `Prompt/` · `Native/`) | ✅ **done** — CONSOLE-SURFACE **v1.3**. `Contract/` (Console·Prompt·Element·TerminalEvent) · `Terminal/` (events + `TerminalCapability`) · `Theme/` (Brand reconciled 1:1 w/ Rust) · `Render/` (17-variant Element mirror + `Wire` encoder, backed enums) · `Prompt/` (full catalog) · `Native/ConsoleFault`. PHPStan level max clean throughout. |
| 5 | Integration run (PHP lib on a live host) | ⏳ **gated** — needs Phase 3 natives + the **P1** runtime (`crates/ripht` core floor + ConsoleExtension). The `Native\Console` seam is the swap point; no rewrite. |
| 6 | Prompt component catalog | ✅ **done** — Input·Password·Confirm·Select·MultiSelect·Number·Path·Tree (pure reducers + trivial state-packing + `run()` loops over `Native\Console`) + Spinner·Progress (reactor-animated). Every reducer unit-tested with synthetic events under `bin/php`. Table = report-Element display; selectable-Table parked (v1.4-if-needed). |
| 7 | Examples + native Windows proof | 🔶 **examples render through the engine** — 15 in `Ripht\Console\Examples\` mirroring the ripht-php idiom; every one now draws a real frame via `Native\Renderer` → the compiled engine (static trees for `elements`/`theming`/`render_modes`; representative widget/composed frames for the prompts + `concurrent_prompts` headline + `cancellation`, each with the real `fromEnv→run` call in its docblock and a "live → Phase 5" note). PHPStan max. **Native Windows proof + the running (live-interactive) headline demo remain (Phase 5 / Phase 7).** |
| 8 | consumer `Tui` integration + release unblock | ⏳ pending — after Phase 3 + P1 make the lib live. |

## Dependency reality (no cross-session block — confirmed by the reactor session 2026-09-27)

- **Phases 2 + 4 are startable now** and independent of the other sessions.
- **Phase 3** waits on **Phase 2** (the render engine it projects), not on the reactor session — the
  ConsoleExtension lives in `crates/ripht`, touching none of ripht-php's native files. Confirmed by the
  reactor session: disjoint trees, disjoint native namespaces (`ripht_console_*`/`ripht_term_*` vs its
  17 `ripht_*`), no wait on its S7.
- **Phases 5–6** consume `ripht-php` at SURFACE v1.6 (the property-`Completion` form, frozen); built to
  the end-state surface, so the reactor session's in-flight sweep is not a blocker either.
- **Build/test target:** the console lib runs under the **real `ripht` runtime** (a `crates/ripht` build
  with the ConsoleExtension registered), NOT the ripht-php sandbox host — the sandbox registers only the
  17 `ripht_*` natives. At P1, ripht's real registration replaces the sandbox; everything registers in
  one place.

## Confirmed cross-session alignment (✅ all 3 sessions, 2026-09-27)

Signed off by `ripht-closing-iteration-release` (console lane), `ripht-php-findings-review` (core/reactor
— authority on workspace/core shape), `consumer-unified-runtime-poc` (consumer/policy + watchdog).

- **Workspace:** `ripht-php` = mechanism-only core; companion PHP libs are **siblings** depending on it
  (`ripht-php-console` is a peer, not a subtree); one-way dependency layering; framework-agnostic.
- **Native taxonomy (WHO-CALLS-IT):** core floor (reactor session's, called by `Ripht\Native\*`) vs
  companion extensions (mine + host, via the EngineExtension seam — `ripht_console_*`/`ripht_term_*`); both
  register in `crates/ripht` at P1.
- **Ownership:** mine = `crates/ripht-console` (one crate, consumers = ripht-cli + this lib + Consumer) ·
  `crates/ripht` `ConsoleExtension` · `ripht-php-console`. Reactor's = `ripht-php` core/host, SURFACE/
  CONTRACT, the 4 core-floor natives. consumer `Tui` = policy consumer.
- **Namespace:** `Ripht\Console\*` + `Ripht\Term\*` mine; `Ripht\Process\*` reactor's.
- **Signals (scoped, prevents a handler conflict):** console interprets a signal ONLY while it owns the
  terminal (raw mode) — `SIGWINCH`→resize, `Ctrl-C`→cancel only while a prompt owns raw mode (ISIG off,
  ^C is a byte). Process-lifecycle signals (`SIGTERM`, cooked-mode `SIGINT`→graceful host shutdown) stay
  core/host; the ConsoleExtension installs no global SIGINT handler; borrowed signals are RAII-returned on
  exit.
- **Duplex:** core-home permanently (reactor drives, their #2); I'm transport #1; co-design the shape
  before their P6; my CONSOLE-SURFACE §5 v1 output path stays (no double-build).
- **#5 capability — binder shape RATIFIED (2026-09-27), my prompts build to it:** Context loses
  `provide`/`get`/`has`/`need`/`bindVerb`; gains `carried(): mixed` + `withCarried(mixed): Context`.
  A prompt declares its terminal capability by the **explicit factory at dispatch** —
  `$c->spawn(fn($ch) => Select::fromEnv($ch->carried())->run($ch))` — reading its own typed field
  (`$this->terminal`), never `$ctx->carried()` in the body (consumer's PHPStan rule allows raw `carried()`
  only inside `Env::of`). Override via `$c->withCarried(Env::of($c)->with(terminal: $x))` (clone-with,
  consumer-side); `onScopeDerived` hook available for prompt-scope tracing. Registry is a
  `Runtime(?Registry)` core input, not a capability. **Prompts are in-process spawn-invokables** (live
  `Channel<TerminalEvent>`, same-scheduler) — they never cross a `runProcess` fork, so the "carried()
  doesn't auto-cross a fork" caveat doesn't apply. **RESOLVED → CONSOLE-SURFACE v1.1 (both-signed
  2026-09-27):** the reactor session confirmed `Runnable extends Projectable` is the fork-crossable
  marker, so §1 no longer types a prompt as `Runnable` — a prompt is an in-process component (`fromEnv`
  + `run(Context): mixed`), and the spawn closure is the `callable(Context)`. Typing it as `Runnable`
  would have let a prompt be passed to `runProcess` and forked (a bug); the new typing forbids it.
- **P1 consolidation is MINE (owner-locked 2026-09-27):** I own landing the core floor (the 17 + the
  reactor session's 4 new core-floor natives: `ripht_process_run`/`ripht_fingerprint`/std-streams/duplex)
  into `crates/ripht`, retiring the sandbox host, and implementing `ripht_process_run`'s forking there
  (spawn fresh php → re-run comproot → deterministic base Env → fork-safe overrides only). The reactor
  session owns the native SHAPE (CONTRACT.md, per-phase handoff). **Timing: P1 lands after console Phase 2
  (render engine), before console Phase 5 (integration run); release cut last.** Phases 2–4 need no live
  host; my `ConsoleExtension` registers alongside the core floor at P1.

## Now / next

- **DONE (the whole build-able-now library + the render loop):** the Rust render engine + the full
  widget vocabulary (golden-tested), the PHP lib end to end (`Contract`/`Terminal`/`Theme`/`Render`/
  `Prompt`/`Native`, PHPStan max), CONSOLE-SURFACE **v1.3** (consumer-ratified), and 15 usage examples that
  now **draw through the compiled engine** (`wire.rs` decoder + `ripht-console-render` binary + PHP
  `Native\Renderer` pipe). Every prompt reducer is unit-tested under `bin/php`. The architecture holds
  throughout: **PHP emits reified state; Rust owns all rendering** — the seam consumer verified clean, and the
  render half is now proven end-to-end (PHP wire → decode → `human::render` → tty).
- **GATED (needs the runtime — Phase 3 + P1):** the `ConsoleExtension` natives — `ripht_console_render`
  as a PhpValue front-end **reusing the `wire.rs` decoder** (no second decoder) + `ripht_term_*` feeding
  the event channel — in `crates/ripht`, then the **P1** bring-up that registers them beside the core
  floor. That swaps the render transport from the process pipe to the in-process native and flips every
  `run()` loop + prompt example from static-frame to live-interactive with NO rewrite — the
  `Native\Console` interface is the swap point. Then Phase 7's native-Windows proof + the running
  `concurrent_prompts` headline, and Phase 8 consumer `Tui` adoption.
- **P3 #1 (Rust-owned forking) design LOCKED with the reactor session** (my impl lane): re-exec
  current_exe child-mode + AF_UNIX socketpair on v7's `[u32 BE len][body]` framing + fiber-park on
  fd-readiness; ReproducingFacts/IdentityFacts two-tier #8 gate; config_snapshot captured-at-call.
  CONTRACT.md `ripht_process_run` written to it; transport read-through delivered. Implemented at P1.

_Sentinel review: consumer holds the boundary + reactor-native review on this program; the full multi-phase
plan is at `~/.claude/plans/ok-lets-begin-the-fuzzy-possum.md` (top "Ripht Console Library" program).
This file is the shared, project-local view + true-north._
