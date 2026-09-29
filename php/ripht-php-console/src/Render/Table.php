<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;

/**
 * A columnar table. `hidden` counts rows left out of this render — counted, not silently
 * dropped, so a truncated table never reads as complete. Mirrors the Rust engine's
 * `Element::Table`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Table implements Element
{
    public ElementKind $kind { get => ElementKind::Table; }

    /**
     * @param list<Column>     $columns
     * @param list<list<Text>> $rows
     */
    public function __construct(
        public readonly array $columns,
        public readonly array $rows,
        public readonly int $hidden = 0,
    ) {}
}
