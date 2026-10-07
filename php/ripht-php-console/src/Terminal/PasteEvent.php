<?php

declare(strict_types=1);

namespace Ripht\Console\Terminal;

use Ripht\Console\Contract\TerminalEvent;

/**
 * A bracketed paste: `$text` arrived as one pasted block rather than keystroke-by-keystroke.
 * The distinction matters — an input prompt inserts a paste literally (no per-char key
 * handling, no accidental submit on a pasted newline).
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class PasteEvent implements TerminalEvent
{
    public TerminalEventKind $kind { get => TerminalEventKind::Paste; }

    public function __construct(
        public readonly string $text,
    ) {
    }
}
