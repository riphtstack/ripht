# ripht-php-console

Themed terminal prompts and rich rendering for PHP tools built on [`ripht-php`](../ripht-php/README.md).
PHP describes *what* to show — an `Element` tree carrying plain state — and the Ripht render engine (Rust)
draws it: glyphs, widths, colors, cursors, animation frames. PHP never builds an escape sequence.

```php
require __DIR__ . '/vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Choice;
use Ripht\Console\Prompt\Select;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    try {
        $target = DuplexConsole::session(
            $c,
            SessionMode::Inline,
            null,                           // Brand; null draws with Brand::default()
            static fn (Context $ctx, Console $console): string => Select::fromEnv($console, 'Deploy to', [
                new Choice('Staging', 'staging'),
                new Choice('Production', 'production'),
            ])->run($ctx),
        );
        echo "Deploying to {$target}\n";
    } catch (ConsoleFault $fault) {
        fwrite(STDERR, $fault->getMessage() . "\n");   // e.g. no terminal: terminal_unavailable
    }
});
```

Run it with the Ripht runtime: `ripht run deploy.php`.

## Two ways to draw

| Path | When | How |
|---|---|---|
| **In-process** — `Session\DuplexConsole` | under `ripht run` (the Ripht runtime) | one duplex session to the runtime's `"console"` endpoint; the handler owns the terminal for the session and restores it when the session closes |
| **Pipe** — `Native\Renderer::draw(list<Element>, bool $ascii = false)` | plain `php`, no runtime | encodes the elements and pipes them to the package's `bin/ripht-console-render` |

Both paths use the same wire (`Render\Wire::encode`) and the same Rust decoder, so a tree draws the same
either way. Live input (key events) needs the in-process path.

## A session

`DuplexConsole::session($ctx, $mode, $brand, $work)`:

- opens the session — `SessionMode::Inline` draws in place, `SessionMode::Alt` uses the alternate screen —
  and parks until the terminal is taken; a refusal throws `Native\ConsoleFault` carrying the reason
  (`terminal_unavailable` when stdin or stdout isn't a terminal, or the process isn't in the foreground);
- runs `$work($ctx, $console)` with the caller's `$ctx` unchanged — the scope's carried value stays the
  application's; the `Console` is passed as an argument;
- holds `echo`/`print` output while the session owns the terminal (up to 1 MiB) and writes it after close;
- closes the session on return and on any exception.

Prompts take the `Console` value: `Input::fromEnv($console, 'Name')->run($ctx)`. The catalog: `Input`,
`Password`, `Confirm`, `Select`, `MultiSelect`, `Number`, `Path`, `Tree`, `Spinner`, `Progress`.

The engine owns the frame, not PHP. A spinner is rendered once and keeps turning, even while PHP holds
the CPU. Long lists are windowed to the terminal's height. A frame identical to the last one is never sent.

## Two components at once

Give each component its own region; the session draws every region as one frame:

```php
static function (Context $ctx, Console $console) use ($choices, $fetch): array {
    assert($console instanceof DuplexConsole);   // session() passes one; region() lives there
    $spinning = $console->region();
    $picking = $console->region();

    [$features] = $ctx->parallel([
        static fn (Context $x): array => MultiSelect::fromEnv($picking, 'Features', $choices)->run($x),
        static fn (Context $x): mixed => Spinner::fromEnv($spinning)->run($x, 'Loading defaults', $fetch),
    ]);

    return $features->value();
}
```

Keys go to the region that subscribed to events last (here the `MultiSelect`). `Region::close()` removes a
region and hands focus back to the one before it.

## A live view

Panes side by side come from `Layout`, and styled text from `Text::markup()`. `Pane::fit()` sizes a pane to
its content, and `Line::of()` is text from the left edge, for a hint bar or a footer. `batch()` sends each
tick's changes as one frame:

```php
static function (Context $ctx, Console $console): void {
    assert($console instanceof DuplexConsole);
    $board = $console->region();
    $status = $console->region();

    foreach ([3, 1, 0] as $open) {
        $console->batch(static function () use ($board, $status, $open): void {
            $board->render(Layout::row([
                Pane::grow(1, new Facts([['desk', Text::markup("[accent]orders[/] [muted]{$open} open[/]")]])),
                Pane::fixed(24, new Facts([['queue', Text::markup($open > 0 ? '[warn]backed up[/]' : '[success]clear[/]')]])),
            ], gap: 2));
            $status->render(new Child(Text::markup("[strong]{$open}[/] tickets waiting")));
        });
        Time::sleep(0.5);
    }
}
```

The engine lays the panes out for the terminal and again on every resize. Markup roles
(`accent`, `muted`, `success`, `warn`, `error`, `info`, `prompt`, `strong`, `plain`) are colored by the
brand theme.

Current limitations, with measurements, are in [`CONSOLE-SURFACE.md`](CONSOLE-SURFACE.md) §5.2.

## Setup

The package depends on `ripht/ripht-php` through a Composer path repository (`../ripht-php`). Its runtime
artifacts are built from the Ripht repository root:

```
cargo xtask php-runtime
```

| Artifact | Used by |
|---|---|
| `bin/ripht` | the runtime tests (`ripht run` with the `"console"` endpoint) |
| `bin/ripht-console-render` | `Native\Renderer` (the pipe path) |
| `tests/fixtures/session-config.json` | `tests/session_wire.php` (the shared config fixture) |

All three are build outputs and are not committed. Code that needs one fails with a message naming the
command above.

## Commands

Run from this package's directory, after `composer install` and the artifact build:

| Command | Checks |
|---|---|
| `composer run stan` | PHPStan level max @ PHP 8.4 |
| `composer run test:reducers` | the prompt reducers, with synthetic events |
| `composer run test:wire` | the session config, render, and inbound-frame bodies; the config matches the Rust fixture |
| `composer run test:protocol` | inbound frame classification and the bounded output hold |
| `composer run test:runtime` | sessions against the real runtime on a pseudo-terminal (`script(1)`) |
| `composer run example:<name>` | draws one of `examples/*.php` through the pipe path |

## Contracts

- [`CONSOLE-SURFACE.md`](CONSOLE-SURFACE.md) — the seam between this library and its consumers: the
  element vocabulary, the render wire, the session protocol (§5.1) and the PHP session (§5.2).
- `ripht-php`'s `SURFACE.md` — the runtime this library is built on.
