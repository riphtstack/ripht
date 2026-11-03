<?php

declare(strict_types=1);

namespace Ripht\Console\Terminal;

use Ripht\Console\Contract\TerminalEvent;

/**
 * The terminal gained or lost focus (`$gained`). A prompt may dim its cursor or pause a
 * spinner while unfocused; purely a rendering hint, never a lifecycle signal.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class FocusEvent implements TerminalEvent
{
    public TerminalEventKind $kind { get => TerminalEventKind::Focus; }

    public function __construct(
        public readonly bool $gained,
    ) {
    }
}
