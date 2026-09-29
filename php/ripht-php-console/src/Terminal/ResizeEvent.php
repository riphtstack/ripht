<?php

declare(strict_types=1);

namespace Ripht\Console\Terminal;

use Ripht\Console\Contract\TerminalEvent;

/**
 * The terminal was resized to `$columns` x `$rows` cells. A prompt re-lays-out its region
 * on receipt; the render engine measures against the new width.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class ResizeEvent implements TerminalEvent
{
    public TerminalEventKind $kind { get => TerminalEventKind::Resize; }

    public function __construct(
        public readonly int $columns,
        public readonly int $rows,
    ) {}
}
