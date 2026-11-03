<?php

declare(strict_types=1);

namespace Ripht\Console\Terminal;

use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Exception\InvalidArgument;

/**
 * A process-lifecycle signal surfaced onto the channel while a prompt owns the terminal
 * (`$signal` is the signal number, e.g. `SIGTERM`). Distinct from a raw-mode Ctrl-C,
 * which arrives as a {@see KeyEvent} byte, not here — per §8, cooked-mode interrupts and
 * termination stay lifecycle concerns the consumer routes to shutdown, not a key.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class InterruptEvent implements TerminalEvent
{
    public TerminalEventKind $kind { get => TerminalEventKind::Interrupt; }

    public function __construct(
        public readonly int $signal,
    ) {
        if ($signal <= 0) {
            throw InvalidArgument::value('signal', 'must be positive');
        }
    }
}
