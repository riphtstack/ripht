# CONSOLE-SURFACE — v1.20 (2026-10-07, mechanism candidate)

The ratified seam between **`ripht-php-console` (terminal mechanism)** and its **consumers** (a plain PHP
CLI, consumer `Tui`/`Console`, any tool). This file IS the boundary: consumers code to it, the lib
implements it, both sides ratify every change — mirroring `ripht-php/SURFACE.md`. Reconciled from consumer's
v0.1 draft + the mechanism-side answers to its four ⚑; **signed off by the consumer consumer + this lib's
owner**. Changes after v1.0 are ratified by both sides.

> **v1.1 (2026-09-27, both-signed):** §1 corrected — a prompt is **NOT** a `Ripht\Contract\Runnable`.
> `Runnable extends Projectable` is the fork-crossable marker; a prompt holds a live
> `Channel<TerminalEvent>` (unprojectable), so typing it as `Runnable` would let it be passed to a
> `runProcess` fork — a bug the new typing forbids at the type level. A prompt is an **in-process
> component** invoked under `spawn`/`parallel`. Caught by the reactor session, ratified by consumer.

> **v1.2 (2026-09-27, owner-directed):** organization — **`Contract/` holds interfaces (contracts)
> ONLY.** Concrete value types and enums move to domain-grouped namespaces: terminal events + their
> enums → `Ripht\Console\Terminal`; `Brand`/`AccentLadder`/`MarkGlyphs` → `Ripht\Console\Theme`; the
> `Element` mirror + `Tone`/`Level`/`Align`/`Column`/`Text`/`RuleStatus` → `Ripht\Console\Render`;
> prompt components → `Ripht\Console\Prompt`; native adapters → `Ripht\Console\Native`. `Contract/`
> keeps only `TerminalEvent`, `Capability`, and the prompt/component interfaces. This is a Ripht-WIDE
> convention (applies to `ripht-php` too — flagged to the reactor session). An interface may `use` a
> concrete type it references (e.g. `TerminalEvent` → `Terminal\TerminalEventKind`); the rule governs
> where a type is DEFINED, not what it references.

> **v1.3 (2026-09-27, owner-approved re-plan):** §10 EXTENDED with a full engine-owned **widget
> vocabulary** for interactive prompts, and the render-intent wire is now **versioned**. Architecture:
> **PHP emits reified state; Rust does ALL rendering.** Nine widget `Element` variants carry state only
> (`Spinner{message,frame}` · `Progress{message,ratio}` · `InputField{label,value,cursor,mask}` ·
> `Confirm{label,value}` · `ChoiceList{label,items,active,filter}` · `MultiChoiceList{…,selected}` ·
> `NumberField{label,value,min,max,step}` · `PathField{…,completions}` · `Tree{nodes,cursor}`); the pure
> Rust renderer owns every glyph, cursor, animation frame, bar fill, checkbox, tree marker, highlight,
> width and color. Animation is reactor-driven (a Spinner fiber bumps the `frame` number and re-emits;
> Rust owns the frame glyph set). The wire gains a `{v, elements}` envelope, refused-as-value on version
> skew, and covers the full `Tone`(6)/`StatusEmphasis`/verdict-`Rule` set. Landed Rust-side
> (golden-tested) + PHP mirror + `Render\Wire` encoder; see §10.

> ~~**v1.4 (2026-09-28, implementation — NOT a contract change):** the render loop is now proven
> end-to-end. The Rust **wire decoder** landed (`crates/ripht-console/src/wire.rs`: all 17 kinds,
> refuses unknown version/kind/field as a value, never a panic) and a compiled **`ripht-console-render`**
> binary draws the decoded tree to the tty. PHP `Native\Renderer::draw()` pipes the encoded wire to it,
> so every example now renders through the compiled engine. The **transport is a process pipe today**;
> the Phase-3 in-process `ripht_console_render` native swaps in via the **same wire + same decoder**
> (a PhpValue front-end over `wire.rs`), with no example change. The v1.3 wire contract is unchanged.~~
> — superseded 2026-10-06 by [v1.19](#v1-19): Composer has no renderer process path.

> **v1.5 (2026-09-28, owner-ratified; core + boundary review signed):** the console is **one bidirectional
> duplex endpoint**, `"console"`, served by `ripht_console::session::console_session` (`fn(SessionSocket)`, the
> blocking std stream a `DuplexSocket` converts into; `crates/ripht-console/src/session.rs`). PHP opens it with the generic `ripht_duplex_open` +
> `ripht_fd_write`; there are **zero console-named natives**. Terminal control is **fixed at open**: the
> first frame carries `{mode, brand}`, the handler takes raw mode (and the alternate screen) on its own tty
> thread and answers ready, and its `Drop` guards restore the terminal on every exit, including a panic.
> The session protocol is §5.1. Removed from `Contract\Console` (owner-approved): `enterRaw`, `leaveRaw`,
> `enterAltScreen`, `leaveAltScreen`. PHP no longer controls the terminal (§8). The handler renders with
> the frame-1 brand or refuses; when a consumer supplies no brand, PHP sends `Brand::default()` (the Ripht
> theme). PHP's session halves are `Session\SessionWire` (config/render encoder, inbound decoder).
> ~~**Owed before Phase 3 draws in-process** (§5.1, "Environment"): the handler must read no process
> environment.~~ — superseded 2026-09-28: delivered in v1.6.

> **v1.6 (2026-09-28, core + boundary signed):** **the handler reads no process environment.** The config frame
> gains `env`, the raw values of an 11-name allowlist that PHP reads with `getenv()` on its own thread; the
> handler resolves them once at open (`ripht_console::facts`). Every byte the handler writes to fd 1 survives
> a non-blocking fd 1, because PHP may have set `O_NONBLOCK` on the shared open file description. A background
> process is refused the terminal. Known limitation: an external signal still skips the restore (§5.1).

> **v1.7 (2026-09-28, core + boundary signed plan; owner-approved round):** the PHP side of an in-process
> session: `Session\DuplexConsole` over `Ripht\Duplex` (§5.2). **The library never writes the scope's
> carried value**, which belongs to the application. The Console travels only as an explicit argument.
> ~~The owner-approved v1.7 plan kept the pipe `Native\Renderer` beside the in-process path.~~ — superseded
> 2026-10-06 by [v1.19](#v1-19): Composer has no renderer process path. The `ripht` binary's
> `console` feature is ~~off by default until Phase 5~~ — superseded 2026-09-28: **on by default** (owner reconfirmed).

> **v1.8 (2026-09-29, boundary rulings RE-1..RE-5 and the region API; owner-directed round):** the engine
> owns time, space and composition. **Wire v2** (§5.1, §10): a spinner carries only its message, and the
> handler animates it. **Viewport fitting** (§5.1): every frame fits the terminal's height, with long lists
> windowed. **Regions** (§5.2): components running side by side draw into one composed frame, with keys going
> to the focused region. **`Console::flush()`** (§5.2): a render is on its way before busy work starts.
> **Emit economy** (§5.2): identical frames are never sent twice.

> **v1.9 (2026-09-29, the CONSUMER foundations asks; boundary-approved plan, owner go):** **batching**
> (§5.2): several region changes, one composed frame. **Wire v3** (§5.1, §10): styled **text spans**
> with theme roles, and a **layout** element (panes in rows and columns, laid out in Rust by taffy). A
> retained element tree with patches is scoped only (§10, "Retained tree"), not built.

> **v1.10 (2026-09-30, the CONSUMER screen asks; boundary-approved plan, owner approved):** a **`fit`** pane
> size, as large as the pane's content, and a **`Line`** element, text from the left edge with no glyph
> (§10). Both are additive on wire v3, so `v` stays 3.

> **v1.11 (2026-09-30, Windows):** the `console` endpoint is registered on Windows too (§5). The wire,
> the session protocol and the PHP API are unchanged. On Windows the foreground rule (§5.1) does not
> apply, because a Windows console has no foreground process group.

> **v1.12 (2026-10-01, a fix to v1.10):** a fit pane keeps at least one line or column, so a one-line
> header never shrinks away (§10 `layout`).

> **v1.13 (2026-10-01, a fix to v1.8):** room for one line shows the first line cut with `…`, never a bare
> `… N more lines` (§5.1 "Every frame fits the terminal").

> **v1.14 (2026-10-01, owner-approved design; core and boundary reviewed):** a **capture** session
> (§5.3): the same handler, decode, layout and render, drawing on no terminal and sending each frame back
> to PHP as text when asked. It is how a screen is tested on the production path. Additive on wire v3.

> **v1.15 (2026-10-01, the CONSUMER screen-test move):** a capture session runs on the deterministic clock
> (§5.3): it holds the clock only while a control's reply is owed. A closed capture session leaves no PHP
> heap behind (on ripht-php SURFACE v1.23's `Duplex::holdTime`, `closedBy()` and `forgetReap`).

> **v1.16 (2026-10-01, owner decision on row 42):** Ctrl-C at a prompt interrupts its scope, and an
> uncaught interrupt exits quietly with status 130 (§8).

> **v1.17 (2026-10-01):** a layout costs about what its panes cost: each pane is drawn once to measure
> it, and that drawing is what its box shows (§10 `layout`). Frames are unchanged.

> **v1.18 (2026-10-01):** text with less than 8 columns of room is cut to one line ending in `…` instead
> of folding a few letters per line (§5.1 "Every frame fits the terminal").

<a id="v1-19"></a>

> **v1.19 (2026-10-06):** Composer owns the PHP API only. The Rust `ripht-console` crate is the sole
> cross-platform renderer; PHP uses it in-process through `ripht run` and never locates, downloads, or
> ships a renderer executable. Prompt constructors are the only public construction API; `fromEnv`,
> `TerminalCapability`, and `ConsoleFault::noConsole()` are removed. Masked input sends placeholders,
> never its value. Public render/session values validate the Rust wire contract before encoding, nested
> layouts stop at 16, and all outbound JSON uses one checked encoder. `Failure`, `InvalidArgument`, and
> `LogicFault` define the PHP failure taxonomy; `Native\ConsoleFault` remains the native-boundary failure.
> Session/component cleanup always runs, and the original setup/work failure wins over cleanup failures.

Machine-checkable form: ~~`php/src/{Contract,Terminal,Theme,Render,Prompt,Native}/*`~~ — superseded 2026-09-28 by the package move, now completed by [v1.19](#v1-19): `src/{Contract,Exception,Terminal,Theme,Render,Prompt,Native,Session}/*` in `php/ripht-php-console/` — `Contract/` is
interfaces only (see v1.2). All PHP is `declare(strict_types=1)`, PHPStan **level max**
@ `phpVersion 80400`, PHP floor **8.4**. ~~The lib depends on `ripht-php` SURFACE v1.6, then
v1.7.~~ — superseded 2026-10-06 by [v1.19](#v1-19): the current dependency is **SURFACE v1.37**.

Public wire limits match Rust exactly: layout `gap` is 0–1000, tree depth is 0–500, nested layouts stop
at 16, and a render body is at most 16 MiB. A Unicode brand glyph is valid UTF-8 containing exactly one
printable, one-column grapheme of 1–32 bytes; its ASCII fallback is exactly one printable byte from
`!` through `~`. A process interns at most 256 distinct brand glyphs.

## The one test that decides every line

> Would a plain, non-Consumer PHP CLI need this? **Yes → MECHANISM**, lives in `ripht-php-console`.
> **No, it encodes an app decision → POLICY**, lives in consumer `Tui`/`Console`.

`ripht-php-console` speaks **only Ripht vocabulary**. No consumer type ever appears in it — no `Err`, no
`Scope`, no consumer `Cancelled`. The mechanism renders + reads events; the consumer classifies + composes.

## §1 — The prompt-component contract (the load-bearing seam)

A prompt is an **in-process component** — a public constructor plus `run(Context): mixed` — invoked under
`Context::spawn`/`parallel`. It is **NOT a `Ripht\Contract\Runnable`**: `Runnable extends Projectable` is
the fork-crossable marker, and a prompt holds a live `Channel<TerminalEvent>` that cannot be projected
across a `runProcess` fork. The **spawn closure** is the `callable(Context)` that constructs and runs it —
`fn($ch) => new Select($console, $label, $choices)->run($ch)`. Its outcome reads as a `Completion`.
Nothing new is invented.

```php
namespace Ripht\Console\Prompt;

/**
 * A prompt component — plain class, no Runnable/Projectable. Constructed and run inside the
 * spawn closure so its live Channel<TerminalEvent> never crosses a fork.
 *
 * @template T
 */
final class Select implements Prompt {
    /** @param list<Choice<T>> $choices */
    public function __construct(
        private readonly \Ripht\Console\Contract\Console $console,
        private readonly string $label,
        array $choices,
    ) {}

    /** Parks on the terminal-event channel; returns the chosen value T. */
    public function run(\Ripht\Contract\Context $ctx): mixed;
}
```

Dispatch — the spawn closure is the `callable(Context)`, never the component:

```php
$choice = $ctx->spawn(fn(\Ripht\Contract\Context $ch) => new Select($console, 'Pick one', $choices)->run($ch));
```

**`Choice<T>` carries a generic value:** `Select<T>` returns the selected **value `T`** (not the `Choice`
wrapper), and `MultiSelect<T>` returns `list<T>`. A prompt returning its bare value means consumer's
`Completed(T)→T` mapping needs no unwrap step.

- Returns **`T`** (the chosen/entered value) on normal completion.
- Its outcome, observed by the runner, is a ripht `Completion` — `Completed($value)` normally,
  `Cancelled` on Ctrl-C-as-event.
- The consumer maps it. consumer `Classify`: `Completed→T`, `Cancelled→` consumer `Cancelled`. **The lib
  never knows those consumer types exist.**

## §2 — Terminal events as reactor input (zero-poll)

~~Raw-mode stdin is a reactor fd source. The lib opens a **plain `Ripht\Channel`** carrying `TerminalEvent`,
fed by the reactor (over the `ripht_term_*` natives → `ripht-terminal`'s `event_feed`); a component parks
on `receive()`, kernel-woken on the next event — no poll loop, no `usleep`.~~ — superseded 2026-09-28 (v1.5):
the handler reads the terminal on its tty thread and sends each event as an event frame over the console
duplex (§5.1); `SessionWire::decode` turns it into a `TerminalEvent`. The lib feeds those into a **plain
`Ripht\Channel`**; a component parks on `receive()`, woken when the duplex fd is readable — no poll loop,
no `usleep`. v1 sessions carry `KeyEvent` and `ResizeEvent` only; mouse, focus, paste and interrupt wait
for Phase 5 and the signals model. Plain channel so it composes
with `select` and concurrent background fibers under the same scope.

**Shape (mirrors `ripht-php`'s `Completion`): a `TerminalEvent` interface + sealed variant classes**, each
carrying its own typed, non-null fields, **plus** a `TerminalEventKind` enum for branch-without-`instanceof`
— the same both-worlds idiom `Completion` landed on (`$status` enum + variant classes), so a consumer reads
terminal events and completions with one idiom across both libs. A single class with nullable-per-kind
fields would force null-checks the sealed form avoids.

```php
// The CONTRACT — interface only:
namespace Ripht\Console\Contract;
use Ripht\Console\Terminal\TerminalEventKind;
interface TerminalEvent { public TerminalEventKind $kind { get; } }

// The concrete types + enums (Ripht\Console\Terminal):
namespace Ripht\Console\Terminal;
use Ripht\Console\Contract\TerminalEvent;

enum TerminalEventKind { case Key; case Mouse; case Resize; case Focus; case Paste; case Interrupt; }
enum KeyCode { case Enter; case Escape; /* … Tab/arrows/Home/End/PageUp-Down/F1-F12 */ }
enum MouseButton { case Left; case Middle; case Right; case WheelUp; case WheelDown; }
enum MouseAction { case Press; case Release; case Drag; case Move; }

final class KeyEvent       implements TerminalEvent { /* ?KeyCode code XOR ?string char + ctrl/alt/shift/meta */ }
final class MouseEvent     implements TerminalEvent { /* button + action + col/row */ }
final class ResizeEvent    implements TerminalEvent { /* columns + rows */ }
final class FocusEvent     implements TerminalEvent { /* gained */ }
final class PasteEvent     implements TerminalEvent { /* text (bracketed — typed vs pasted) */ }
final class InterruptEvent implements TerminalEvent { /* signal identity — §8 Ctrl-C→cancel */ }
```
Field set is the consumer floor; the lib surfaces whatever `ripht-terminal`'s feed carries beyond it.

## §3 — The component catalog (policy-free Units)

Ships IN the lib — the event loop + cursor movement + filtering + incremental render is identical for
every consumer, so it is MECHANISM:

`Input` · `Password` · `Confirm` · `Select` · `MultiSelect` · `Number` · `Path` · `Spinner` · `Progress` ·
`Tree`

Each is **policy-free**: its constructor receives a `Console` plus its structural configuration and its
`run()` returns `T`. The prompt never receives a separate `Brand`: `DuplexConsole::session()` accepts the
optional session brand, defaults it to `Brand::default()`, and the injected `Console` exposes it through
`brand()`. Public constructors reject values outside the Rust wire contract; there is **no** baked
theming, app semantics, or i18n. Everything above that line is consumer (§7).

## §4 — Render engine, Brand, and render-intents

The render engine is Rust-side (`crates/ripht-console`, promoted from Consumer's `render/`). A PHP component
computes interaction **state** (selected index, filter text, cursor) and emits a structured render
**intent**; Rust renders width-aware/unicode-correct. **PHP never builds ANSI.**

The render-intent is **not a bespoke schema — it is the engine's `Element` content model** (§10). PHP
builds an `Element` tree + state and emits it as a **versioned wire value** through the `"console"`
duplex endpoint (§5.1). Its Rust handler runs the `wire.rs` decoder on the frame bytes and renders
in-process. The Composer package has no renderer binary or process transport.

```php
namespace Ripht\Console\Theme;   // concrete value type — NOT Contract/ (v1.2)

final readonly class Brand {
    public function __construct(
        public AccentLadder $accent,  // base→emphasis ramp
        public MarkGlyphs   $marks,   // success/error/warn/info/prompt/cursor
    ) {}
}
```
Laws: `Brand` carries **accent + marks only** — semantic colors (green=success…) and box-drawing are
**universal, owned by the engine**, never in `Brand`. Body text is never repainted. **`Brand` TYPE ∈ this
lib; `Brand` VALUES ∈ consumer.**

## §5 — Output path / duplex (v1 scope)

v1 = reactor-events-in (§2) + a **narrower Rust-owned framed output path** for render intents, shaped as
the **first concrete instance of the general PHP↔Rust duplex**. v1 does NOT require the full general
channel implemented; it DOES require the output frame shape to be a specialization of the general duplex —
nothing console-only that gets torn out. The general channel + a browser/WASM transport land later as an
extension, not a rewrite.

### §5.1 — The console session protocol (v1.5)

Frames are `[u32-BE len][body]` (the duplex layout, `ripht-php/CONTRACT.md`); every body is one JSON value.
PHP builds and parses bodies only through `Session\SessionWire`.

~~Every body carries `"v":1`.~~ — superseded 2026-09-29 (v1.8): every body carries `"v":2`, and the table
below shows v2. Each side refuses the other's version: a v1 config is `config_invalid` ("config.v must be
2"), and PHP counts a v1 frame as malformed.
~~every body carries `"v":2`~~ — superseded 2026-09-29 (v1.9): every body carries `"v":3`, with the same
rule one version on. A v2 config is `config_invalid` ("config.v must be 3"). The PHP package and the Ripht
runtime hosting the `console` endpoint must be updated together. The bodies below are shown at v3, which
adds the §10 spans and `layout` shapes. [v1.10] It also takes the `line` element and the `{"fit": true}`
pane size, additively: a v3 body without them decodes as before.

| Direction | Body | When |
|---|---|---|
| PHP → handler | `{"v":3,"mode":"inline"\|"alt","brand":{…},"env":{…}}` (v1.6 adds `env`) | first frame, exactly once |
| handler → PHP | `{"v":3,"ready":true}` | once the terminal is taken; PHP sends nothing more until it reads this |
| PHP → handler | `{"v":3,"elements":[…]}` (the §10 wire) | any number; the handler draws the newest |
| handler → PHP | `{"v":3,"event":{"kind":"key",…}}` · `{"kind":"resize",…}` | per terminal event |
| handler → PHP | `{"v":3,"refused":<code>,"detail":<text>}` | once, last, if the session ends for any reason PHP didn't start |

- **Brand** in the config mirrors `Theme\Brand` 1:1: `accent.{dark,light}.{rule,mark,accent}.{rgb,indexed}`,
  `marks.{wedge,chevron,star,success,error,warn,info,prompt,cursor}.{unicode,ascii}`. It is required; the
  handler never falls back to a default. Unicode glyphs are exactly one printable, one-column grapheme of
  1–32 UTF-8 bytes; ASCII fallbacks are exactly one printable byte from `!` through `~`. A process keeps at
  most 256 distinct glyphs. `crates/ripht-console/tests/fixtures/session-config.json` is a valid config carrying
  `Brand::default()`, tested on both sides.
- **Why ready:** the duplex may coalesce PHP's outbound frames latest-wins. A render sent before the config
  landed could replace it, so terminal control is bookended at open and never rides that lane.
- **Refusal codes** (match `refused`, never `detail`): `config_invalid` · `terminal_unavailable` (stdin or
  stdout is not a terminal, or the terminal is already owned — so a second concurrent session refuses) ·
  `terminal_failed` · `stream_corrupt` · `peer_stalled` (PHP left 1024 event frames unread). `detail` is at
  most 200 bytes and never echoes frame content.
- **Off-tty fails closed.** The handler checks that fd 0 and fd 1 are terminals before it writes a single
  terminal byte. In a serving worker fd 1 is the host's response transport, so the handler refuses
  `terminal_unavailable` and never writes there.
- **[v1.6] Foreground only.** The handler also refuses `terminal_unavailable` unless this process is the
  foreground process group of fd 0 and fd 1 (`tcgetpgrp` on those same descriptors). So a background job
  (`ripht run x.php &`) can't take raw mode from the shell. A fork child is refused one step earlier:
  the host gives it stdin=`/dev/null`. A process moved to the background mid-session (Ctrl-Z, then
  `bg`) is Phase 5 signals scope. [v1.11] On Windows a console has no foreground process group, so only
  the terminal check applies.
- **[v1.6] Environment.** `env` carries exactly `TERM`, `COLORTERM`, `COLORFGBG`, `NO_COLOR`, `CLICOLOR`,
  `CLICOLOR_FORCE`, `COLUMNS`, `LC_ALL`, `LC_CTYPE`, `LANG` and `RIPHT_THEME`. Each is `null` (unset) or a
  string of at most 256 bytes; a missing or extra name is `config_invalid`. `SessionWire::config` reads them
  with `getenv()` and sends an over-long value as `null`. The handler resolves them once at open with the
  same rules the environment-reading path uses: color depth, glyph set, background, and whether to color.
  `COLUMNS` overrides the measured width. The color decision follows anstream 1.0.0's automatic precedence
  (pinned exactly, sources cited in `facts.rs`) **except `CI`**, which is not on the list. On a terminal
  whose `TERM` advertises no color, `CI` turns color on in anstream but not in a session.
- **[v1.6] fd 1 may be non-blocking.** Every byte the handler writes to fd 1 — repaints, cursor, and the
  alternate-screen enter and leave — goes through `ripht_terminal::TerminalOutput`. It resumes from the
  byte offset and waits for writability, bounded at 1 s. A write that exceeds the bound ends the session
  `terminal_failed` after restore.
- **Frame cap:** 16 MiB of body (below the generic 64 MiB `Frame::MAX_BODY`). `SessionWire::render` refuses a
  larger render before sending it.
- **A bad render frame is drawn as a red diagnostic;** the session keeps running.
- **[v1.8] The engine owns the spinner clock.** While the shown frame holds a spinner, the handler redraws
  it every 80 ms from one session clock. The clock starts when a spinner first appears, keeps running
  across renders that still show one, and stops when none is shown. It adds no thread: it rides the tty
  thread's 20 ms input poll. Nothing draws once PHP has closed. A turning spinner means **the session is
  alive, not that PHP is making progress**: it turns while PHP holds the CPU.
- **[v1.8] Every frame fits the terminal.** The handler draws at most `rows − 1` lines, because a frame of
  exactly the screen's height scrolls its first line away and the next repaint could not rewind to it.
  `ChoiceList`, `MultiChoiceList` and `Tree` are windowed around their active item. Each window is
  stateless (the same list and room always give the same window), with muted `↑ N more` / `↓ N more`
  counts. Several lists share the room, the smallest first. Whatever still doesn't fit is cut at the
  bottom, with a muted `… N more lines`. [v1.13] Room for one line only shows the first line instead, cut
  to the width and ending in a muted `…`, so a one-line box (a `Pane::fixed(1)` hint, a status line)
  never shows a bare count. [v1.18] Text with less than 8 columns of room after its marker and indent
  (a line, a listing item, a child, a facts value, a status, a message, a rule's status) is cut to one
  line ending in a muted `…` instead of folding a few letters per line; with 8 or more it folds as before.
  A resize re-fits the shown frame in the handler, with no round
  trip to PHP. Capture sessions use their explicitly requested dimensions.
- **PHP must keep draining events.** The handler never blocks its tty thread on PHP. Past 1024 unread
  frames it ends the session `peer_stalled`.
- **Teardown order, every end:** leave the alternate screen → restore raw mode → send the refusal (if any)
  → `shutdown(Both)`. Everything still queued plus the refusal gets at most 1 s once closing begins. PHP
  sees EOF only after the last byte, so it reads to EOF.
- **Host assumption:** a write to a peer that has closed returns `EPIPE`. That relies on the host process
  ignoring `SIGPIPE`, which every Rust `main` does from startup. A host that restores the default `SIGPIPE`
  disposition would be killed instead.
- ~~**[v1.6] KNOWN LIMITATION: signals skip the restore.** `ripht run` installs no signal handlers, so an
  external SIGINT or SIGTERM kills the process without running the handler's `Drop`, and the terminal
  stays raw or on the alternate screen. The `Drop` guards cover return, error and panic, not signals.
  Ctrl-C typed in raw mode is a key event and is unaffected. The fix is the owner's signals model (Phase 5).~~
  — superseded 2026-09-29: `ripht run` now observes SIGINT and SIGTERM (ripht-php SURFACE, `Runtime::run`).
  The first signal cancels cooperatively, and a session's duplex drains, waiting up to 1.5 s for the
  handler's EOF and restore. A second signal, or 2 s with no exit, forces the exit, with the handler's
  `Drop` restore running inside a 500 ms join. ~~The restore on a real pty is not yet proven by a console test.~~
  — superseded 2026-09-29: proven on a real pty by `tests/runtime` cases `sigterm_mid_prompt_restores`
  (exit 143, 0.03 s after the signal), `sigint_mid_prompt_restores` (exit 130) and
  `sigterm_in_busy_php_restores` (PHP spinning without parking, so the forced exit ends it: exit 143,
  about 2.0 s after the signal). Each checks that the alternate screen is left, the cursor is shown, and
  the terminal is cooked afterwards.
- ~~**Environment — owed before Phase 3 draws in-process:** today each draw measures the viewport through
  `Viewport::of`, which reads `COLUMNS`, `CI`, `COLORTERM`, `TERM`, `COLORFGBG` and `RIPHT_THEME` from the
  process environment (`terminal.rs:83,121`, `theme.rs:392-479`). In-process that runs on the handler
  thread while PHP may call `putenv()`, which is an unsynchronized `getenv`/`setenv` race. Fix: PHP resolves
  those facts and sends them in the config frame; the handler reads no environment and takes width from
  the terminal device and resize events. This adds fields to the config frame, so it is a v1.6 contract change.~~
  — superseded 2026-09-28: delivered in v1.6 (the Environment bullet above).


### §5.2 — The PHP session: `DuplexConsole` (v1.7)

```
DuplexConsole::session($ctx, SessionMode, ?Brand, fn (Context $ctx, Console $console): T): T
-> flush()                         pending SAPI/host output reaches the terminal while it is still PHP's
-> DuplexConsole::open(…)          Duplex 'console' (CoalesceLatest) -> config -> park until ready
-> ob_start(OutputHold, 64 KiB)    echo/print held while the handler owns the terminal
-> $work($ctx, $console)           $ctx unchanged: carried() is the application's, never the library's
finally
-> flush held buffers -> close() -> write held output (+ a dropped-bytes line if the cap was hit)
```

- **Open** parks until the handler's ready frame arrives. A refusal throws `ConsoleFault::refused($refusal)`
  carrying the §5.1 code; a close before ready throws `ConsoleFault::closed()`.
- **Inbound frames** are classified by `Session\SessionProtocol`, which never throws; a throwing duplex
  handler would tear the session down. A malformed frame is counted and dropped. Events go into a
  1024-slot channel. If the channel is full, PHP isn't draining, so the session closes and the next call
  throws `ConsoleFault::overflow()`.
- **Prompts** take the Console as a value: `new Input($console, 'Name')->run($ctx)`. A consumer that
  wants it reachable through nested calls threads it, or puts it in its OWN environment.
- **Held output is bounded at 1 MiB** (`Session\OutputHold`). Past it, bytes are counted and dropped; the
  next console call throws `ConsoleFault::outputOverflow($dropped)`; after restore the held output is
  written, then one line naming the dropped count. Output is never interleaved with a draw.
- **Output-buffer cleanup is ordered and loss-aware.** A nonremovable top buffer refuses the session
  before the endpoint opens. Once open, the wrapper starts its own hold, releases every buffer the work
  added, closes the console, then replays held output. Every cleanup step is attempted. A setup/work
  failure remains the thrown failure; without one, the first cleanup failure surfaces.
- ~~**One component draws per session at a time.** `render()` replaces the session's whole frame, and every
  prompt reads the one event channel. Two components drawing, or two prompts reading, in the same
  session overwrite each other's frame and split the keys. Run components one after another, or give each
  its own session. Composing several components into one frame is planned.~~ — superseded 2026-09-29
  (v1.8) by the regions bullet below.
- **[v1.8] Regions.** `DuplexConsole::region(): Session\Region` adds a part of the frame. A `Region` is a
  `Console` drawn after every region before it. The session is itself the first region, so one component
  at a time needs no region. Every render or clear sends the whole composed frame, meaning every open
  region's element in creation order, as one body.
  - **Focus:** key events go to the region that called `events()` last and is still open; with none
    subscribed, they go to the session's own channel. Resize events go to the session and every
    subscribed region.
  - **`clear()`** empties a region and keeps its focus, since a prompt that returns leaves its last frame up.
  - **`Region::close()`** is idempotent. It removes the region from the frame, redrawing when it was
    showing something, and gives focus back to the region that subscribed before it. It also closes the
    region's channel, so a fiber parked on it wakes with `ChannelClosed`. Calls after close throw
    `ConsoleFault::closed()`, and the session closes whatever regions are left when it ends.
- **[v1.8] `flush()`** parks until the rendered frame is written toward the handler, for at most 0.5 s. A
  render is only queued, so work that holds the CPU straight after rendering calls `flush()` first, or the
  frame is not drawn until the work yields. `Prompt\Spinner` flushes before its work, and `Prompt\Progress`
  flushes a report at most every 50 ms. It is best-effort: a timeout or an ended session is reported by the
  next render or close, not by `flush()`.
- **[v1.8] Identical frames are sent once.** The session keeps the last body it sent and skips an
  identical one, and clearing an empty region sends nothing. A prompt still renders after every event,
  but an event that leaves its view unchanged (a Down at the last item, a resize it ignores) costs one
  encode and no emit.
- **[v1.9] `batch(callable(): T): T`** runs its callable and sends the frame the region changes inside it
  make, once, when it returns. Inside, a render, clear or close only marks the frame changed. A nested
  batch sends at its outermost end. When the callable throws, its changes are still sent before the
  exception reaches the caller, so the terminal never lags the regions. A live view updating k regions
  per tick sends one frame, not k. It is on `DuplexConsole` only; the `Console` interface is unchanged.
- **Single terminal owner.** While a session is open, fd 1 and fd 2 are the handler's. Buffered PHP output
  is held as above. **fd-level writers are unsupported during a session**: `Std::out()`/`Std::err()`, direct
  `fwrite(STDERR)`, child processes, and engine warnings written straight to a descriptor. They bypass
  output buffering and would interleave with the handler's draws. Core deliberately doesn't enforce this,
  because it would need to know about console sessions.
- **`close()`** is idempotent and returns only once the handler has restored the terminal: it calls
  `Duplex::finish()`, which sends the last pending render, half-closes, and parks until the handler — having
  left the alternate screen and restored the terminal's modes — closes its end. Output written after
  `session()` returns lands on the restored terminal. A handler that doesn't close within the bound (2 s)
  closes the channel and throws `ReactorFault('duplex_finish_timeout')`; when `$work` itself threw, its
  exception is the one the caller gets.
  ~~**[v1.8] KNOWN DEFECT (core, fix in progress):** in about 1 run in 20–30, `Duplex::finish()` writes the last
  render but never half-closes, so the close runs into its bound and throws `duplex_finish_timeout`. The
  handler is not involved: its reader sees EOF only when the bound expires.~~ — superseded 2026-09-29: PHP
  did half-close. ~~On macOS the handler re-read its socket every 50 ms to observe EOF.~~ — superseded
  2026-10-07 (v1.20): the socket is nonblocking and the reader sleeps on descriptor readiness plus an
  explicit teardown wake. PHP's half-close makes the descriptor readable, and the next read observes EOF;
  no periodic wake remains.
- **Output order under `ripht run`:** output written before a session opens reaches the terminal before
  the session's first draw — `ripht run` writes each PHP output chunk straight to fd 1.
- **[v1.11] Platforms:** `ripht run` registers the `console` endpoint on Linux, macOS and Windows. On
  Windows the handler's socket is the non-blocking loopback TCP pair. The reader and writer wait on a
  Winsock event plus an explicit teardown event, never on a socket timeout. [v1.14] A Windows console write blocks while the
  window is paused, for example during a QuickEdit text selection: since v1.11, `TerminalOutput` on
  Windows is one blocking `write_all` and flush (ripht-terminal `output.rs`), so the handler waits until
  the window is released, PHP's frames coalesce meanwhile, and the restore on exit waits the same way.
- ~~**CURRENT LIMITATIONS, measured on a real pty** (terminal still raw after `session()` returns; a render
  just before `close()` dropped; pre-session output landing inside the session)~~ — superseded 2026-09-28:
  all three fixed (`Duplex::finish()`; per-chunk stdout under `ripht run`), each pinned by a runtime test
  on a real pty.
- **Where a session can open:** only a process whose fd 0 and fd 1 are the user's terminal, in its
  foreground (§5.1). A `ripht serve` worker never can, because ~~its fd 0 is the request pipe~~ — superseded 2026-09-28: its fd 0 is
  `/dev/null` (core K4, `b78f1b4`: request frames moved to a CLOEXEC duplicate, since PHP's `STDIN` had been
  a dup of the request pipe). So the tty
  check refuses `terminal_unavailable`. That's what protects a developer's terminal when a worker's fd 1
  is app stdout.

### §5.3 — Capture sessions (v1.14)

A capture session is a `console` session that draws on no terminal. The handler takes the same path as
for a terminal (decode, layout, render) and sends each frame to PHP as plain text when PHP asks for it,
so a screen under test runs exactly the code it runs live.

```text
PHP  -> config   {"v":3,"mode":"capture","columns":C,"rows":R,"brand":{…},"env":{… all null}}
PHP  <- ready    {"v":3,"ready":true}
PHP  -> render   {"v":3,"elements":[…]}                       kept; nothing is drawn
PHP  -> press    {"v":3,"press":{"id":n,"code"|"char",…}}     <- the key event, with "seq":n
PHP  -> resize   {"v":3,"resize":{"id":n,"columns":c,"rows":r}} <- a resize event, with "seq":n
PHP  -> flush    {"v":3,"flush":{"id":n}}                     <- {"v":3,"event":{"kind":"frame","seq":n,"text":…}}
```

- **Deterministic.** The handler reads frames one at a time, in the order PHP sent them, and draws only
  on a flush: never on a clock, and a spinner's frame does not advance. A frame event is the render of
  everything sent before its flush, so a test waits on a `seq`, never on time. PHP opens capture sessions
  `Policy::lossless()`, so no control frame is coalesced away.
- **Hermetic.** Every frame renders from fixed facts: no color, ASCII glyphs, the session's size, one line
  short of `rows` as on a terminal. The environment and the process terminal are never read, and the
  foreground and tty checks are skipped, because there is no terminal to take.
- **Bounded.** `columns` and `rows` are 1 to 1000, else `config_invalid`. A frame whose text would not fit
  in one frame (`MAX_FRAME`) ends the session `terminal_failed`. A `press`, `resize` or `flush` that does
  not decode, or that arrives on an `inline` or `alt` session, ends it `control_invalid`.
- **Cheap.** Nothing is kept per frame. Open, one frame and close cost about 0.3 ms, and 500 sessions in
  a row leave the open-descriptor count where it started (`tests/capture_lifecycle.rs`). The handler joins
  its reader and writer threads before it returns, and a leaked thread would hold its socket clone, so a
  flat descriptor count also means no thread outlived its session.
- **Faithful.** The Rust parity test compares capture output with the standalone renderer for the same
  elements. Composer tests exercise capture only; the Composer package never locates the standalone binary.
- **Ordered after the press, not after the screen.** The handler answers a flush as soon as it has echoed
  the press before it, so a frame can show the screen before it handled the key. The test takes the key
  (or resize) from `console()->events()` itself and hands it to the screen, letting it render, before it
  calls `frame()`. A frame taken inside `batch()` shows the state from before the batch.
- **[v1.15] Virtual time.** Under `Runtime::deterministic()`, a capture session holds the clock only
  while a reply is owed: from each `press`, `resize` or `flush` until its key event, resize event or frame
  arrives, through the open and ready exchange, through the close, and never for a render. Without the
  hold on close, 499 of 500 deterministic closes timed out on a deadline the clock had jumped to (the
  runtime case `capture_sessions_close_on_virtual_time`). A reply still in flight at close no longer
  counts (`capture_close_after_an_unread_press`). With nothing owed, `Time::sleep`,
  `within` and periodic timers advance virtually past the open session, and a press and its frame are
  never overtaken by a virtual timer (the runtime case `capture_runs_on_virtual_time`). A hold that waits
  the runtime's `heldClockLimit` (10 s by default) for a reply ends the session: the next call throws
  `ConsoleFault::broken()` naming why, and so does `close()` (`capture_stuck_hold_fails_by_name`). Live
  sessions are unchanged: they never release the clock, and their faults read as before.
- **[v1.15] No heap kept.** A closed capture session leaves nothing reachable: under the deterministic
  runtime, 1,000 sessions after a warm-up grow the PHP heap by 0 bytes (the case allows 4 KiB) and leave no
  clock state (the runtime case `capture_sessions_keep_no_php_heap`).
- **Fails by name.** A test that never reads the events its presses come back as fills the 1024-deep
  events channel, and the next call throws `ConsoleFault::overflow()` (the runtime case
  `capture_unread_events_fail_by_name`). `press()` refuses a key that is not exactly one named key or one
  character with `Exception\InvalidArgument`, before it is sent.
- **PHP:** `Session\Capture::open(Context, int $columns, int $rows, ?Brand)` and
  `Capture::session(Context, $columns, $rows, ?Brand, callable(Context, Capture): T)`. On the handle:
  `console()` is the `DuplexConsole` the screen renders to and reads events from; `press(KeyEvent): int`,
  `resize(int, int): int` and `frame(): string` (flush, then wait for that frame). `KeyEvent` and
  `ResizeEvent` carry `?int $seq`: the id of the capture control they answer, `null` from a terminal.

## §6 — Console and Context dependency

~~Build against Context's **AUTHORITY half only** (`spawn`, park-on-`Channel`, `withDeadline`, `cancel`).
Acquire terminal access as **one enum-backed `Capability`** (`interface Capability extends \UnitEnum`,
**verified on php@8.4 — this lib's floor**: compiles, `instanceof Capability` + `instanceof \UnitEnum`
both hold, `->value` works), never via `Context->need()`. Target the end-state surface (Completion property form;
enum caps). Build against `ripht-php` SURFACE **v1.6**.
Reduction: console needs authority + one terminal capability, not Context's capability-half, so the
Context→authority-only split lands on its own timeline without blocking console.~~ — superseded
2026-10-06 by [v1.19](#v1-19).

`DuplexConsole::session()` passes one `Console` to its work callable. Prompt and component constructors
receive that value explicitly; no package capability enum or `fromEnv()` lookup exists. The caller's
`Context` remains the source of channel parking, structured concurrency, deadlines, and cancellation,
and the console package never reads or replaces its carried application value.

## §7 — What consumer owns (explicitly OUT of the lib)

| Concern | Owner |
|---|---|
| Prompt event loop, cursor, filter, incremental render | console lib |
| Component catalog as policy-free Units | console lib |
| Render engine, box-drawing, semantic colors | console lib (Rust) |
| `Brand` TYPE, `Element` mirror TYPES, `Console` interface | console lib |
| `Brand` VALUES (accent, glyphs), `Element` VALUES | consumer `Tui` |
| Flow/wizard composition, prompt sequencing | consumer `Tui` |
| Validation policy, i18n, label resolution | consumer `Tui`/`Console` |
| Mapping a `Completion` into consumer `T`/`Err`/`Cancelled` | consumer `Classify` |

## §8 — Cancellation and cleanup (cannot be skipped)

- ~~**Ctrl-C** in raw mode is read as a key event and TRANSLATED to Context cancellation — a parent-scope
  cancel and a Ctrl-C both surface as `Cancelled`. **One cancellation model.**~~ — superseded 2026-10-01
  (v1.16): **Ctrl-C** in raw mode is read as a key event and TRANSLATED to an **interrupt** of the prompt's
  scope (`Context::interrupt()`, ripht-php SURFACE v1.24), the cause SIGINT delivers. Both still surface as
  `Cancelled`, the one cancellation model, but the cause now tells them apart: a parent cancel keeps its
  own cause, and a Ctrl-C is `Interrupt`. An interrupt nothing catches ends `Runtime::run` quietly with
  status 130, with no fatal error and no stack trace. An app that catches it carries on, for example
  treating Ctrl-C as "back". Every prompt that reads Ctrl-C does this: `Confirm`, `Input`, `MultiSelect`,
  `Number`, `Path`, `Select`, `Tree` (the runtime cases `ctrl_c_at_a_prompt_exits_130_quietly` and
  `ctrl_c_interrupts_every_prompt`).
- ~~**Raw-mode + alt-screen restoration cannot be skipped:** the lib restores the cooked terminal (and
  leaves the alternate buffer) on ANY exit (return, cancel, fault) via `finally`/`onReap`. A prompt that
  leaves the terminal raw after a cancel is a defect.~~ — superseded 2026-09-28 (v1.5): **raw-mode + alt-screen
  restoration cannot be skipped, and it is not PHP's job.** The console handler's `Drop` guards restore the
  terminal on every exit — PHP closing the session, a refusal, a panic — on the tty thread that took it
  (§5.1). PHP closes the session; it never restores the terminal. A terminal left raw after any exit is a
  handler defect.
- Deadlines only tighten.

## §9 — Render mode (default + optional override)

Every output is an `Element` render-intent over the one output path; the difference is a **render mode**
the lib owns:

- **Inline redrawable region** (Consumer's promoted `render/live.rs` `Console`): redraw a card on the current
  terminal. ~~Off-tty execution falls back to a pipe-safe transcript.~~ — superseded 2026-10-06 by
  [v1.19](#v1-19): a live session refuses when stdin or stdout is not a terminal; capture mode is the off-terminal
  rendering path.
- **Alt-screen mode** (enter/leave the alternate buffer, RAII-restored exactly like raw-mode) — the
  full-screen path for navigable Table/Tree/TUI output.

~~**Mode is a per-component mechanism default with an optional consumer override** where a component supports
both (one enum param).~~ — superseded 2026-10-06 by [v1.19](#v1-19): the session owner passes
`Session\SessionMode` to `DuplexConsole::session`; prompt constructors take the injected `Console` and do
not select a mode. [v1.5] The mode is fixed for a session at open. Changing mode means a new session:
layout is the lib's, while display-context choice is the consumer's (a wizard step wants a `Table`
inline; a data browser wants it full-screen).

## §10 — The `Element` mirror + Tone set + render-intent wire (co-defined)

The PHP `Element` mirror TYPES live in `Ripht\Console\Render` (concrete mechanism vocabulary — NOT
`Contract/` per v1.2; consumer builds values, the types are the lib's). Mirrors the Rust engine's
`element.rs`:

- `Element` variants: `Heading{level}` · `Facts` · `Table{columns,rows}` · `Status{tone,emphasis,subject,
  detail}` · `Listing` · `Child` · `Line` [v1.10] · `Rule{status}` · `Message{tone,text,hint}`.
- **[v1.10] `line{text}`.** Text from the left edge, with no glyph and no indent, folding flush left at the
  terminal's width: a hint bar over a list, a status line under it. `text` is a `Text`, plain or spans.
  PHP: `Line::of(string|Text)`.
- Supporting: `Tone` · `Level{Title,Section}` · `StatusEmphasis` · `Align{Start,End}` · `Column` ·
  `Text{text,muted}` · `RuleStatus`.
- **[v1.9] Styled text spans.** A `Text` is `{text, muted}` or, when styled, `{spans: [{text, role}]}`.
  `role` is one of `plain accent muted success info warn error prompt strong`, resolved by the theme as
  `Tone` is, so no consumer names a color. On the Rust side, `Text.text` stays the whole string, and span
  ends are byte offsets into it, so folding, column widths and layout measure the same string, styled or
  not. PHP builds `Text::spans(list<Span>)`, or `Text::markup('[accent]desk[/] [muted]3 open[/]')`, which
  parses once at build time: `[[` is a literal `[`, roles don't nest, and an unknown role, an unclosed
  role or a stray `[/]` throws `Exception\InvalidArgument`. A string with no `[` is plain text and is
  never parsed.
  **Scope:** spans ride on `Text`, so they cover facts values, table cells, listing items and child
  lines, and line text [v1.10]. `Message`, `Heading`, `Status` and the widget labels stay plain strings.
- **[v1.9] `layout{direction: row|column, gap, children: [{size: {grow: n} | {fixed: n} | {fit: true} [v1.10], element}]}`.**
  `gap` is an integer from 0 through 1000.
  - Panes side by side or stacked. A `grow` pane takes a share of the room left after the `fixed` panes;
    a `fixed` pane is exactly n columns in a row, or n lines in a column. A column with a `grow` pane
    fills the available height.
  - The engine lays the panes out with taffy's flexbox solver and draws each element inside its box, so a
    list in a short pane windows and text in a narrow one folds, or is cut under 8 columns (§5.1). A row's lines are cut or padded to each
    box's width by display width, and a cut styled line ends in a reset.
  - A resize lays the panes out again in the handler, with no round trip to PHP. Layouts nest to depth 16;
    depth 17 is refused as a value.
  - [v1.17] Each pane is drawn once to measure it, and its box shows that drawing, cut to the box when
    the box is shorter. A column of a fit line, a growing 50-item list and a fit line allocates under
    twice what the same three elements do without the layout; a row, which draws a fit pane at the width
    it wants and again at the width it gets, under four times.
  - PHP: `Layout::row/column(list<Pane>, gap)`, `Pane::grow(n, $element)`, `Pane::fixed(n, $element)`.
  - **[v1.10] `{fit: true}`:** a pane as large as its content: its natural width in a row, the lines it
    draws at the column's width in a column. When the layout is short of room, `grow` panes give up their
    room first; a fit pane shrinks only once they are at zero, and `fixed` panes never shrink. [v1.12] A fit
    pane never shrinks below one line (one column in a row), so a one-line header or footer never
    disappears; when those floors alone pass the room, the frame's height cut ends it in a "… N more
    lines" line rather than dropping panes from the middle. A column is
    still height-filling only when it has a `grow` pane. Limits in a row, where a fit pane is measured
    without a width: a `Child` line is at most 95 columns wide (88 of text after its indent), and a nested
    layout measures as the 100 columns it is drawn at when there is no width. PHP: `Pane::fit($element)`. `Size` carries a `SizeKind` (`Grow`, `Fixed`, `Fit`)
    where it carried `bool $grows`.
- ~~**[v1.9] Which exception a builder throws.** An argument a caller wrote wrong throws
  `\InvalidArgumentException`: it's a bug in the call, such as a `Size`/`Pane` share or extent outside
  0–65535. Content that fails to parse throws `ConsoleFault`, because it can come from data at run time
  (`Text::markup()`), and `ConsoleFault` is the one type a console caller catches.~~ — superseded
  2026-10-06 by [v1.19](#v1-19): public value and markup errors throw `Exception\InvalidArgument`, internal state
  errors throw `Exception\LogicFault`, and `Native\ConsoleFault` is limited to native/session failures;
  all implement `Exception\Failure`.
- **`Tone` = the full semantic set: `Success · Error · Warn · Info · Muted · Prompt`** — so the engine owns
  every color and no consumer ever names a hex. This closes `Element`.
- **[v1.3] Interactive-widget variants (engine-rendered from reified state):** `Spinner{message}` (~~`frame`~~ —
  superseded 2026-09-29, v1.8: the engine owns the frame)
  · `Progress{message,ratio}` · `InputField{label,value,cursor,mask}` · `Confirm{label,value}` ·
  `ChoiceList{label,items,active,filter}` · `MultiChoiceList{label,items,active,selected}` ·
  `NumberField{label,value,min,max,step}` · `PathField{label,value,cursor,completions}` ·
  `Tree{nodes,cursor}` (with `TreeNode{label,depth,expandable,expanded}`, depth 0–500). **These carry STATE ONLY.** The
  pure Rust renderer (`crates/ripht-console` `widget.rs`) owns every glyph, cursor placement, animation
  frame set + ascii fallback, bar fill, checkbox, tree marker, highlight, width and color — no render or
  glyph decision ever lives in PHP. ~~`ElementKind` is now 17 cases (8 report + 9 widget).~~ — superseded
  2026-09-30 (v1.10): `ElementKind` has 19 cases, the 9 report elements (`Line` included), the 9 widgets
  and `Layout`. Landed +
  golden-tested Rust-side; PHP mirror in `Render/`.
- ~~**Animation is reactor-driven, render stays pure:** a `Spinner`/`Progress` fiber (under the component
  scope — the sanctioned cadence exception) bumps the `frame`/`ratio` *number* on a frame clock and
  re-emits; the engine renders each intent purely, owning the frame glyph set. Tiny per-frame payloads.~~
  — superseded 2026-09-29 (v1.8): the handler animates a spinner itself (§5.1), so PHP renders it once. A
  `Progress` is redrawn only when the work reports a new ratio.
- **[v1.9] Retained tree (scoped, not built).** A Rust-kept element tree that PHP updates with
  set/insert/remove/move patches by node id, so a changed value would cost a few bytes instead of a
  frame. Before it can be built:
  - The session's duplex coalesces latest-wins, so patches would need a lossless lane, or sequence
    numbers with a resync to a full frame.
  - Ids must be stable and scoped per region, with collisions refused as a value.
  - A patch should re-lay out only the dirty subtree.
  - It would be a wire v4 with its own section here.

  The decision is to measure first: with `batch()` and frame dedupe, a multi-region tick is one encode
  and one emit. It is built only if a measured live view shows frame encode or transfer to be the cost.

**`Element` is a CLOSED, ratified vocabulary.** Consumers compose only from the ratified variant set;
they never subclass `Element` — inventing a render primitive is mechanism, which is the lib's. If a
consumer ever needs a primitive the set lacks, that is a ratified addition here, not a consumer extension.

- **[v1.3] Render-intent wire — versioned envelope, decoder-shaped.** ~~`{v: 1, elements: [{kind, …}, …]}`~~
  — superseded 2026-09-29 by v1.8's v2 spinner wire; ~~v2~~ — superseded 2026-09-29 by v1.9. The current
  envelope is `{v: 3, elements: [{kind, …}, …]}`
  where each element is an assoc keyed by its backed-`ElementKind` `kind` token (lowercase; widget kinds
  snake_case, e.g. `input_field`, `multi_choice_list`) carrying its reified fields; enums travel as their
  `->value`; `Text` is `{text, muted}`. The PHP `Render\Wire::encode(list<Element>): array` is the single
  encoder (never hand-craft wire); the Rust decoder (`crates/ripht-console/src/wire.rs`, promoting Consumer's
  `render/native.rs` pattern) reads it **destructively, refusing unknown keys/kinds/enums as a VALUE** (a
  rendered red diagnostic, never a panic) and **refuses an unknown `v` as a value** too. This extends
  Consumer's (unversioned) terminal wire with the `v` envelope + full `Tone`(6)/`StatusEmphasis`/verdict-`Rule`
  coverage its decoder lacked. ~~**Landed [v1.4]:** `Render\Wire` encoder + the Rust `wire.rs` decoder +
  the `ripht-console-render` binary, proven end-to-end over a pipe transport.~~ — superseded 2026-10-06
  by [v1.19](#v1-19): Composer uses the in-process endpoint and the standalone renderer remains a Rust parity-test
  artifact only. ~~The Phase-3
  `ConsoleExtension` reuses `wire.rs` as a PhpValue front-end (no second decoder).~~ — superseded 2026-09-28
  (v1.5): the console handler decodes the frame bytes with `wire.rs` itself; there is no PhpValue front-end
  and no second decoder.

~~The animation frame clock (Spinner/Progress re-emitting a frame each `Time::sleep(interval)`) is a
**sanctioned rendering-cadence exception** to ripht-php's "wait on kernel events, never periodic timers"
law — a frame clock is cadence, not readiness-polling. It is kept honest structurally: the animation fiber
is spawned under the component's scope, and by ripht-php's structured-concurrency law a context cannot
report `Completed` while a child fiber is live, so when the work completes (or Ctrl-C cancels) the scope
closes and the frame loop is cancelled with it. **An animation outliving its work is structurally
impossible; a test asserts exactly that.**~~ — superseded 2026-09-29 (v1.8): PHP has no frame clock. The
handler's clock (§5.1) stops when the spinner leaves the frame or the session closes, so an animation
cannot outlive its session. The `Spinner` prompt clears its line when its work settles.

## §11 — Ratification

**v1.0 — frozen 2026-09-27, both sides** (this lib's owner + the consumer consumer). The consumer consumer
signed off; the two previously-open items are closed — `TerminalEvent` shape = interface + sealed variant
classes + `TerminalEventKind` enum (§2); the render-intent wire's consumer contract is versioned /
validated-at-emit / refused-as-value, with the exact bytes the lib's to finalize (§10). Changes after v1.0
are ratified by both sides, same loop that took `ripht-php`'s SURFACE to v1.6.

**v1.5 — 2026-09-28.** The console duplex endpoint and its session protocol (§5.1), control fixed at open, and the
removal of the four `Console` terminal-control methods. The owner ratified the removal; the Consumer side
has no callers of them. The core worker (endpoint wiring) and the boundary review (source gate on the
handler, `142a0b8`) signed.

**v1.6 — 2026-09-28.** The config frame's `env` allowlist, facts resolved once at open with no environment read on the
handler thread, the foreground rule, resilient fd-1 output, and the signals limitation stated. Core (E1-C5)
and the boundary review signed the plan (`.roadmap/plan-console-e1.md`); the boundary source gate is pending.

**v1.7 — 2026-09-28.** §5.2: `DuplexConsole` and the `session()` bracket, the never-write-carried rule, the 1 MiB
output hold, the single-owner rule for fd-level writers, and the serve-worker reason. The owner approved the
round, with the renderer kept and `console` ~~off~~ **on** by default (owner reconfirmed 2026-09-28). The boundary source gate is pending.

**v1.8 — 2026-09-29.** Wire v2 and the engine-owned spinner clock (RE-1, RE-2), viewport fitting (RE-4),
regions and focus (the region API ruling, including close waking a parked reader), `Console::flush()` on
ripht-php's `Duplex::flush`, and identical frames sent once (RE-5). The boundary review ruled on each
before it was built; the phase commits went to its gate one by one.

**v1.9 — 2026-09-29.** `batch()` (§5.2), styled text spans and the `layout` element on wire v3 (§5.1, §10),
and the retained-tree scoping note. These answer the CONSUMER foundations asks. The boundary review approved
the plan, and the owner gave the go; each part went to the boundary gate as it landed.

**v1.10 — 2026-09-30.** The `fit` pane size and the `line` element on wire v3 (§5.1, §10), with `Size`
carrying a `SizeKind`. These answer the CONSUMER screen asks. The boundary review approved the plan, and the
owner approved it; it goes to the boundary gate before it lands.

**v1.11 — 2026-09-30.** The `console` endpoint on Windows (§5), with the session's socket waits in
`WSAPoll`, and the foreground rule scoped to platforms that have a foreground process group (§5.1). No wire
or PHP API change.

**v1.12 — 2026-10-01.** A fit pane keeps at least one line or column (§10 `layout`): measured on CONSUMER
screens, a one-line fit header shrank to nothing under overflow. The boundary seat found it and gates the
fix.

**v1.13 — 2026-10-01.** A frame or box with room for one line shows its first line cut with `…`, not a
bare count (§5.1): measured on CONSUMER screens, a one-line hint or failure line wider than the terminal
showed only "… N more lines". The boundary seat found it and gates the fix.

**v1.14 — 2026-10-01.** Capture sessions (§5.3): the `capture` config mode, the `press`, `resize` and
`flush` controls, the `frame` event, `seq` on key and resize events, the `control_invalid` refusal, and
`Session\Capture`. The QuickEdit write pause on Windows, recorded for v1.11's blocking output (§5.2).
`Mode::Capture` is a new variant of the public `session::Mode`, so a consumer's exhaustive match on it needs
the new arm. The owner approved the design in place of
an in-process render native; core and the boundary seat reviewed it.

**v1.15 — 2026-10-01.** Capture sessions on the deterministic clock, and no heap kept after close (§5.3),
on core's `Duplex::holdTime`, `closedBy()` and `Context::forgetReap` (ripht-php SURFACE v1.23). Found by the
boundary seat's CONSUMER screen-test move.

**v1.16 — 2026-10-01.** Ctrl-C at a prompt interrupts instead of cancelling (§8), on ripht-php SURFACE
v1.24's `Context::interrupt()` and `Runtime::run`'s quiet exit 130. This is the owner's decision on row 42:
Ctrl-C used to end the process with a PHP fatal error and a stack trace.

**v1.17 — 2026-10-01.** Layout measuring (§10 `layout`): per frame at 80×23, the column above allocates
14 KB, down from 81 KB (8.3 KB without the layout), and a row of two 12-item lists 12 KB, down from 66 KB
(3.8 KB without it). Pinned by `crates/ripht-console/tests/layout_allocations.rs`. Found in the CONSUMER
screen review.

**v1.18 — 2026-10-01.** Narrow text (§5.1): under 8 columns of room, a body is cut to one line ending in
`…` (`...` in ASCII), so at 5 columns a listing item reads as one line instead of one letter per line.
Found in the CONSUMER screen review.

**v1.19 — 2026-10-06.** Composer exposes the PHP API only and renders through the in-process Rust console
session. Prompt constructors receive `Console` directly; the package has no `Renderer`, `fromEnv()`, or
`TerminalCapability`. Public values enforce the Rust wire limits, masked input sends placeholders, and
session cleanup preserves the original setup or work failure while still attempting every release step.

**v1.20 — 2026-10-07.** Mechanism candidate: terminal input exposes an explicit cross-thread waker and
waits indefinitely unless the spinner supplies its 80 ms deadline. Session sockets are nonblocking and
wait on readiness plus explicit teardown wakes; the writer uses only the one-second closing deadline.
Normal exit, refusal, panic, peer half-close, and cancellation join both I/O threads after restoring the
terminal. No wire or PHP API change.
