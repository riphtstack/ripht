# CONSOLE-SURFACE — v1.2 (2026-09-27, both sides)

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

Machine-checkable form: `php/src/{Contract,Terminal,Theme,Render,Prompt,Native}/*` — `Contract/` is
interfaces only (see v1.2). All PHP is `declare(strict_types=1)`, PHPStan **level max**
@ `phpVersion 80400`, PHP floor **8.4**. The lib depends on `ripht-php` at **SURFACE v1.6**.

## The one test that decides every line

> Would a plain, non-Consumer PHP CLI need this? **Yes → MECHANISM**, lives in `ripht-php-console`.
> **No, it encodes an app decision → POLICY**, lives in consumer `Tui`/`Console`.

`ripht-php-console` speaks **only Ripht vocabulary**. No consumer type ever appears in it — no `Err`, no
`Scope`, no consumer `Cancelled`. The mechanism renders + reads events; the consumer classifies + composes.

## §1 — The prompt-component contract (the load-bearing seam)

A prompt is an **in-process component** — a `fromEnv` factory plus a `run(Context): mixed` — invoked under
`Context::spawn`/`parallel`. It is **NOT a `Ripht\Contract\Runnable`**: `Runnable extends Projectable` is
the fork-crossable marker, and a prompt holds a live `Channel<TerminalEvent>` that cannot be projected
across a `runProcess` fork. The **spawn closure** is the `callable(Context)` that constructs and runs it —
`fn($ch) => Select::fromEnv($ch->carried(), $label, $choices, $brand)->run($ch)` — which is also the §6
dispatch point where the prompt declares its terminal capability. Its outcome reads as a `Completion`.
Nothing new is invented.

```php
namespace Ripht\Console\Prompt;

/**
 * A prompt component — plain class, no Runnable/Projectable. Constructed and run inside the
 * spawn closure so its live Channel<TerminalEvent> never crosses a fork.
 *
 * @template T
 */
final class Select {
    /** @param list<Choice<T>> $choices */
    public function __construct(
        public readonly \Ripht\Console\Contract\Terminal $terminal,
        public readonly string $label,
        public readonly array  $choices,
        public readonly \Ripht\Console\Contract\Brand $brand,
    ) {}

    /** The §6 capability read at dispatch: `Terminal` comes from the carried scope value. */
    public static function fromEnv(
        mixed $carried,
        string $label,
        array $choices,
        \Ripht\Console\Contract\Brand $brand,
    ): self;

    /** Parks on the terminal-event channel; returns the chosen value T. */
    public function run(\Ripht\Contract\Context $ctx): mixed;
}
```

Dispatch — the spawn closure is the `callable(Context)`, never the component:

```php
$choice = $ctx->spawn(
    fn(\Ripht\Contract\Context $ch) => Select::fromEnv($ch->carried(), 'Pick one', $choices, $brand)->run($ch),
);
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

Raw-mode stdin is a reactor fd source. The lib opens a **plain `Ripht\Channel`** carrying `TerminalEvent`,
fed by the reactor (over the `ripht_term_*` natives → `ripht-terminal`'s `event_feed`); a component parks
on `receive()`, kernel-woken on the next event — no poll loop, no `usleep`. Plain channel so it composes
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
`Table` · `Tree`

Each is **policy-free**: structural config + injected `Brand`, returns `T`. **No** baked theming, **no**
validation beyond structural, **no** app semantics, **no** i18n. Everything above that line is consumer (§7).

## §4 — Render engine, Brand, and render-intents

The render engine is Rust-side (`crates/ripht-console`, promoted from Consumer's `render/`). A PHP component
computes interaction **state** (selected index, filter text, cursor) and emits a structured render
**intent**; Rust renders width-aware/unicode-correct. **PHP never builds ANSI.**

The render-intent is **not a bespoke schema — it is the engine's `Element` content model** (§10). PHP
builds an `Element` tree (the `Ripht\Console\Contract` mirror) + state, and emits it as a **versioned
wire value** via `Native\Renderer` (→ `ripht_console_render`); Rust decodes PhpValue→`Element`→
`human::render`→bytes (the decoder is Consumer's promoted `render/native.rs`).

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

## §6 — Capability and Context dependency (churn-proof)

Build against Context's **AUTHORITY half only** (`spawn`, park-on-`Channel`, `withDeadline`, `cancel`).
Acquire terminal access as **one enum-backed `Capability`** (`interface Capability extends \UnitEnum`,
**verified on php@8.4 — this lib's floor**: compiles, `instanceof Capability` + `instanceof \UnitEnum`
both hold, `->value` works), never via `Context->need()`. Target the end-state surface (Completion property form;
enum caps). Build against `ripht-php` SURFACE **v1.6**.
Reduction: console needs authority + one terminal capability, not Context's capability-half, so the
Context→authority-only split lands on its own timeline without blocking console.

## §7 — What consumer owns (explicitly OUT of the lib)

| Concern | Owner |
|---|---|
| Prompt event loop, cursor, filter, incremental render | console lib |
| Component catalog as policy-free Units | console lib |
| Render engine, box-drawing, semantic colors | console lib (Rust) |
| `Brand` TYPE, `Element` mirror TYPES, terminal `Capability` TYPE | console lib |
| `Brand` VALUES (accent, glyphs), `Element` VALUES | consumer `Tui` |
| Flow/wizard composition, prompt sequencing | consumer `Tui` |
| Validation policy, i18n, label resolution | consumer `Tui`/`Console` |
| Mapping a `Completion` into consumer `T`/`Err`/`Cancelled` | consumer `Classify` |

## §8 — Cancellation and cleanup (cannot be skipped)

- **Ctrl-C** in raw mode is read as a key event and TRANSLATED to Context cancellation — a parent-scope
  cancel and a Ctrl-C both surface as `Cancelled`. **One cancellation model.**
- **Raw-mode + alt-screen restoration cannot be skipped:** the lib restores the cooked terminal (and
  leaves the alternate buffer) on ANY exit (return, cancel, fault) via `finally`/`onReap`. A prompt that
  leaves the terminal raw after a cancel is a defect.
- Deadlines only tighten.

## §9 — Render mode (default + optional override)

Every output is an `Element` render-intent over the one output path; the difference is a **render mode**
the lib owns:

- **Inline redrawable region** (Consumer's promoted `render/live.rs` `Console`: redraw-a-card, pipe-safe
  transcript fallback) — the default for single/multi-line prompts (Input/Select/MultiSelect/Spinner/
  Progress).
- **Alt-screen mode** (enter/leave the alternate buffer, RAII-restored exactly like raw-mode) — the
  default for full-screen navigable Table/Tree/TUI.

**Mode is a per-component mechanism default with an optional consumer override** where a component supports
both (one enum param): layout is the lib's, display-context choice is the consumer's (a wizard step wants a
`Table` inline; a data browser wants it full-screen).

## §10 — The `Element` mirror + Tone set + render-intent wire (co-defined)

The PHP `Element` mirror TYPES live in `Ripht\Console\Render` (concrete mechanism vocabulary — NOT
`Contract/` per v1.2; consumer builds values, the types are the lib's). Mirrors the Rust engine's
`element.rs`:

- `Element` variants: `Heading{level}` · `Facts` · `Table{columns,rows}` · `Status{tone,emphasis,subject,
  detail}` · `Listing` · `Child` · `Rule{status}` · `Message{tone,text,hint}`.
- Supporting: `Tone` · `Level{Title,Section}` · `StatusEmphasis` · `Align{Start,End}` · `Column` ·
  `Text{text,muted}` · `RuleStatus`.
- **`Tone` = the full semantic set: `Success · Error · Warn · Info · Muted · Prompt`** — so the engine owns
  every color and no consumer ever names a hex. This closes `Element`.
**`Element` is a CLOSED, ratified vocabulary.** Consumers compose only from the ratified variant set;
they never subclass `Element` — inventing a render primitive is mechanism, which is the lib's. If a
consumer ever needs a primitive the set lacks, that is a ratified addition here, not a consumer extension.

- **Render-intent wire:** a versioned value (`{v, element-tree, state}`) on the same discipline as
  ripht-php's `Wire`. The consumer's only requirements — and all three hold — are: **versioned ·
  validated at emit · refused-as-value on version skew (never rendered wrong)**. The exact wire *bytes*
  are the lib's (mechanism) to finalize as `element.rs` + the encoder land; consumer builds `Element`
  *values* through the mirror types and never hand-crafts wire.

The animation frame clock (Spinner/Progress re-emitting a frame each `Time::sleep(interval)`) is a
**sanctioned rendering-cadence exception** to ripht-php's "wait on kernel events, never periodic timers"
law — a frame clock is cadence, not readiness-polling. It is kept honest structurally: the animation fiber
is spawned under the component's scope, and by ripht-php's structured-concurrency law a context cannot
report `Completed` while a child fiber is live, so when the work completes (or Ctrl-C cancels) the scope
closes and the frame loop is cancelled with it. **An animation outliving its work is structurally
impossible; a test asserts exactly that.**

## §11 — Ratification

**v1.0 — frozen 2026-09-27, both sides** (this lib's owner + the consumer consumer). The consumer consumer
signed off; the two previously-open items are closed — `TerminalEvent` shape = interface + sealed variant
classes + `TerminalEventKind` enum (§2); the render-intent wire's consumer contract is versioned /
validated-at-emit / refused-as-value, with the exact bytes the lib's to finalize (§10). Changes after v1.0
are ratified by both sides, same loop that took `ripht-php`'s SURFACE to v1.6.
