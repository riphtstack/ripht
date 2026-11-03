<?php

declare(strict_types=1);

namespace Ripht\Console\Terminal;

use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Exception\InvalidArgument;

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
        /** In a capture session, the id of the resize this answers; null from a terminal. */
        public readonly ?int $seq = null,
    ) {
        if ($columns < 0 || $rows < 0) {
            throw InvalidArgument::value('terminal size', 'must be nonnegative');
        }
        if ($seq !== null && $seq < 0) {
            throw InvalidArgument::value('seq', 'must be nonnegative');
        }
    }
}
