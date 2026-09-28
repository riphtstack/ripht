<?php

declare(strict_types=1);

namespace Ripht\Console\Contract;

use Ripht\Console\Theme\Brand;
use Ripht\Contract\Channel;
use Ripht\Contract\Context;

/**
 * The terminal capability a prompt runs against — the one seam between the pure prompt components and
 * the native terminal. A component pulls a `Console` from its scope's carried value (`fromEnv`), reads
 * events off {@see Console::events()}, and emits render-intents through {@see Console::render()}; it
 * never touches a native directly.
 *
 * The concrete implementation is native-backed (the Phase-3 `ConsoleExtension`: `ripht_term_*` feed the
 * event channel, `ripht_console_render` takes the encoded intent). This interface is all the components
 * depend on, so they build + unit-test against it with no runtime — the pure reducers need nothing but
 * synthetic {@see TerminalEvent}s, and only `run()` touches this seam.
 */
interface Console
{
    /**
     * The terminal-event channel for this scope — a plain reactor channel a prompt parks on
     * (kernel-woken, zero-poll). Cancelling the context releases the park.
     *
     * @return Channel<TerminalEvent>
     */
    public function events(Context $ctx): Channel;

    /** Emit one render-intent — the engine encodes + draws it (the caller never builds bytes). */
    public function render(Element $element): void;

    /** Clear the current live region before the next redraw. */
    public function clear(): void;

    /** Enter raw mode (`ISIG` off, unbuffered) so keys arrive as events; restored by `leaveRaw`. */
    public function enterRaw(): void;

    /** Restore cooked mode. Must run on every exit path (a prompt uses `finally`). */
    public function leaveRaw(): void;

    /** Switch to the alternate screen buffer (full-screen widgets); restored by `leaveAltScreen`. */
    public function enterAltScreen(): void;

    /** Leave the alternate screen buffer, restoring the prior terminal contents. */
    public function leaveAltScreen(): void;

    /** The brand the engine renders this prompt's chrome with. */
    public function brand(): Brand;
}
