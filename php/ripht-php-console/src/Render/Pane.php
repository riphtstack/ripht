<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;

/** One pane of a {@see Layout}: the element drawn in it, and the pane's {@see Size}. */
final readonly class Pane
{
    public function __construct(
        public Size $size,
        public Element $element,
    ) {
    }

    /** A pane taking a share of the room left after the fixed panes. */
    public static function grow(int $share, Element $element): self
    {
        return new self(Size::grow($share), $element);
    }

    /** A pane exactly `$cells` columns (in a row) or lines (in a column). */
    public static function fixed(int $cells, Element $element): self
    {
        return new self(Size::fixed($cells), $element);
    }

    /** A pane as large as its content: a hint line over a list, a label beside a value. */
    public static function fit(Element $element): self
    {
        return new self(Size::fit(), $element);
    }
}
