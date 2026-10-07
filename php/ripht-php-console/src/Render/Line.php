<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;

/**
 * Text from the left edge with no glyph and no indent, folding flush left: a hint bar over a list,
 * a status line under it. Mirrors the Rust engine's `Element::Line`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Line implements Element
{
    public ElementKind $kind { get => ElementKind::Line; }

    public function __construct(
        public readonly Text $text,
    ) {
    }

    /** A line of plain text, or of styled {@see Text}. */
    public static function of(string|Text $text): self
    {
        return new self(is_string($text) ? new Text($text) : $text);
    }
}
