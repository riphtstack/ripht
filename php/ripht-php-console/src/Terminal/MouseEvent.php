<?php

declare(strict_types=1);

namespace Ripht\Console\Terminal;

use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Exception\InvalidArgument;

/**
 * A mouse action at a terminal cell. `$column`/`$row` are 1-based cell coordinates as the
 * terminal reports them.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class MouseEvent implements TerminalEvent
{
    public TerminalEventKind $kind { get => TerminalEventKind::Mouse; }

    public function __construct(
        public readonly MouseButton $button,
        public readonly MouseAction $action,
        public readonly int $column,
        public readonly int $row,
    ) {
        if ($column < 1 || $row < 1) {
            throw InvalidArgument::value('mouse coordinates', 'must be 1-based');
        }
    }
}
