<?php

declare(strict_types=1);

namespace Ripht\Console\Contract;

use Ripht\Console\Theme\Brand;
use Ripht\Contract\Channel;
use Ripht\Contract\Context;

/**
 * The terminal capability a prompt runs against — the one seam between the pure prompt components and
 * the terminal. A component takes the `Console` a session hands its work through its constructor, reads events
 * off {@see Console::events()}, and emits render-intents through {@see Console::render()}; it never
 * touches a native directly.
 *
 * The concrete implementation opens ONE duplex session to the `"console"` endpoint through the generic
 * `ripht_duplex_open` + `ripht_fd_write` natives — there are no console-specific natives. It sends
 * {@see \Ripht\Console\Session\SessionWire::config()} first and waits for the handler's ready frame
 * before sending anything else, then sends {@see \Ripht\Console\Session\SessionWire::render()} bodies
 * and decodes inbound bodies with {@see \Ripht\Console\Session\SessionWire::decode()} into the event
 * channel. Raw mode and the alternate screen are fixed at session open by the config's mode; the Rust
 * handler enters them and restores them itself on every exit, so no prompt manages terminal modes.
 *
 * This interface is all the components depend on, so they build + unit-test against it with no
 * runtime — the pure reducers need nothing but synthetic {@see TerminalEvent}s, and only `run()`
 * touches this seam.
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

    /**
     * Waits, briefly, until what has been rendered is on its way to the terminal. A render is queued,
     * not written: work that holds the CPU straight after rendering calls this first, or the frame
     * is not drawn until the work yields. Best-effort — a session too slow to take the frame within
     * the bound is reported by the next render or close, not here.
     */
    public function flush(): void;

    /** The brand the engine renders this prompt's chrome with. */
    public function brand(): Brand;
}
