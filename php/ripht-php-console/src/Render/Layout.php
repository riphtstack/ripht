<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * Panes side by side (a row) or stacked (a column). The engine sizes each pane to the terminal and
 * draws its element inside it, so a list in a short pane windows and text in a narrow one folds; a
 * resize lays the panes out again with no round trip. A pane's element may be another layout. Mirrors
 * the Rust engine's `Element::Layout`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Layout implements Element
{
    private const int MAX_GAP = 1000;

    public ElementKind $kind { get => ElementKind::Layout; }

    /** @param list<Pane> $panes */
    public function __construct(
        public readonly Direction $direction,
        public readonly array $panes,
        public readonly int $gap = 0,
    ) {
        Validation::instances('panes', $panes, Pane::class);
        if ($gap < 0 || $gap > self::MAX_GAP) {
            throw InvalidArgument::value('gap', 'must be between 0 and ' . self::MAX_GAP);
        }
    }

    /**
     * Panes side by side, `$gap` columns apart.
     *
     * @param list<Pane> $panes
     */
    public static function row(array $panes, int $gap = 0): self
    {
        return new self(Direction::Row, $panes, $gap);
    }

    /**
     * Panes stacked, `$gap` lines apart.
     *
     * @param list<Pane> $panes
     */
    public static function column(array $panes, int $gap = 0): self
    {
        return new self(Direction::Column, $panes, $gap);
    }
}
