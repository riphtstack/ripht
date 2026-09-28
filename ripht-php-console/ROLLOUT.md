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
| 3 | `ConsoleExtension` natives (`crates/ripht`) | ⏳ pending — depends on **Phase 2** (projects render-engine values), NOT on the reactor session |
| 4 | Scaffold `ripht-php-console` PHP lib (domain-grouped: `Contract/` interfaces-only, `Terminal/`, `Theme/`, `Render/`, `Prompt/`, `Native/`) | 🔄 **in progress** — skeleton (`composer.json` PSR-4 `Ripht\Console\`, path-dep on ripht-php, `phpstan.neon` max@8.4, `.gitignore`) + §2 `TerminalEvent` family landed & PHPStan-max clean. **Structure (owner-directed, CONSOLE-SURFACE v1.2, Ripht-wide):** `Contract/` = interfaces ONLY (`TerminalEvent`, later `Capability`); concrete types in domain folders — events + enums → `Terminal/`, `Brand`→`Theme/`, `Element` mirror→`Render/`, components→`Prompt/`, adapters→`Native/`. §2 `TerminalEvent` family → `Terminal/` (`d46358f`), §10 `Element` render-intent mirror → `Render/` + `Contract/Element` interface (`6e77c78`, 8 variants + `Tone`/`Level`/`Align`/`StatusEmphasis`/`Text`/`Column`/`RuleStatus`/`ElementKind`; PHPStan max clean, closed-vocabulary dispatch verified). §4 `Brand` reconciled (Stage A, owner-approved plan) — Rust `theme.rs` `Brand` widened so semantic + interaction glyphs (`success`/`error`/`warn`/`info`/`prompt`/`cursor`) are brand-supplied with engine defaults (colors + box-drawing stay engine-owned; 85 Rust tests, goldens intact); PHP `Theme/` (`Brand`·`AccentLadder`·`MarkGlyphs`·`GroundRamp`·`Swatch`·`Glyph`) PHPStan max clean, `Brand::default()` ↔ Rust `Brand::default()` correspondence verified + selective glyph override. **Stage B UNDERWAY — §10 EXTENDED to a full engine-owned widget vocabulary (owner-approved re-plan):** PHP emits reified state (enums/values), Rust does ALL rendering (cursor/frames/bars/highlight/width) — `human::render`/`widget.rs` stays a pure `Element→String` fn, golden-testable now; PHP `render(state)` is trivial packing. B1 started: Rust `widget.rs` + `Element::Spinner{message,frame}` (engine-owned braille frame set + ascii baton fallback, accent-styled, wraps; 89 tests, `254b2b1`). **Remaining B1 widgets: `InputField`·`ChoiceList`·`MultiChoiceList`·`Confirm`·`NumberField`·`PathField`·`Progress`·`Tree` (Rust `element.rs` variants + `widget.rs` rendering, golden-tested). Then B2 PHP `Render/` widget mirror + backed-string enums · B3 versioned render-intent wire (`{v,elements}`, extends Consumer's decode; §10→v1.3, consumer co-ratify) · Stage C components (reducers + trivial packing + run loops + `Native\Console`) · Stage D `Choice<T>`/`Capability`/contracts · Stage E examples (runnable at Phase 5). `ripht_console_render`/`ripht_term_*` natives stay Phase-3-gated.** |
| 5 | Terminal-events + render-intent PHP surface | ⏳ pending — depends on Phase 3 (natives) |
| 6 | Prompt component catalog (policy-free Units) | ⏳ pending — depends on Phase 4+5 |
| 7 | Examples + native Windows proof | ⏳ pending |
| 8 | consumer `Tui` integration + release unblock | ⏳ pending |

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

- **Now:** Phase 2 render engine **functionally complete** (`crates/ripht-console` — 9 modules green;
  `banner` deferred to Phase K brand-identity). The engine renders every `Element` deterministically,
  redraws a live region with a pipe-safe fallback, styles parser help, and stamps the JSON value
  contract. Renamed the live-region type `Console`→`LiveRegion` (clearer in a crate named
  ripht-console); Consumer's serve-trace methods dropped for one generic `write_line` escape hatch.
- **Next:** Phase 3 — the `ConsoleExtension` natives in `crates/ripht` (`ripht_console_render` projects
  `Element`-intent → `human::render`; `ripht_term_*` open a terminal-event channel). This is where the
  console lane meets the core at **P1** (the ConsoleExtension registers alongside the core floor).
- **Parallel:** Phase 4 — scaffold the PHP `Contract/` mirror of the frozen surface (flag any consumer
  implication in a mirror type to consumer before it sets).
- **P3 #1 (Rust-owned forking) design LOCKED with the reactor session** (my impl lane): re-exec
  current_exe child-mode + AF_UNIX socketpair on v7's `[u32 BE len][body]` framing + fiber-park on
  Process Events; ReproducingFacts/IdentityFacts two-tier #8 gate; config_snapshot captured-at-call.
  CONTRACT.md `ripht_process_run` written to it; transport read-through delivered (4 frame-format flags).

_Sentinel review: consumer holds the boundary + reactor-native review on this program; the full multi-phase
plan is at `~/.claude/plans/ok-lets-begin-the-fuzzy-possum.md` (top "Ripht Console Library" program).
This file is the shared, project-local view + true-north._
