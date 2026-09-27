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

- **[`CONSOLE-SURFACE.md`](CONSOLE-SURFACE.md) — v1.0 FROZEN (2026-09-27, both sides).** The PHP seam;
  co-ratified with the consumer consumer. Changes ratified by both sides.
- Native floor: the console natives are a **new `EngineExtension` in `crates/ripht`** (mirrors roadmap item
  `HostControlExtension`) — **independent of ripht-php's `native.rs`/`reactor.rs`**, so there is no
  file collision with the reactor session's `ripht_*` floor.
- PHP lib builds against **ripht-php SURFACE v1.6** (Completion property form + enum caps), Context's
  **authority half only**, terminal access via an **enum `Capability`** (verified on php@8.4).

## Phase status

| Phase | Scope | State |
|---|---|---|
| 1 | Ratify `CONSOLE-SURFACE.md` to v1.0 | ✅ **done — frozen, both-signed** |
| 2 | Rust render engine (`crates/ripht-console`) | 🔄 **in progress** — `theme` ✓ (`d20fc84`), `element` ✓ (`ddb3c3c`), `report` ✓; **remaining: human → surface → terminal → live → help** |
| 3 | `ConsoleExtension` natives (`crates/ripht`) | ⏳ pending — depends on **Phase 2** (projects render-engine values), NOT on the reactor session |
| 4 | Scaffold `ripht-php-console` PHP lib (`Contract/`, `Native/`, composer, phpstan, stubs) | ⏳ pending — startable now against the frozen surface |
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

## Now / next

- **Now:** Phase 2 — promote `report` then `human` (the pure `Element→String` renderer, the heart), then
  `surface`/`terminal`/`live`/`help`. Finalize the render-intent wire bytes as the encoder lands.
- **Parallel:** Phase 4 — scaffold the PHP `Contract/` mirror of the frozen surface.

_Full plan (this session's private planning artifact): the multi-phase console-library program. This
file is the shared, project-local view of it._
