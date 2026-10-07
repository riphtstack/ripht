<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * A multi-choice list: like {@see ChoiceList} but each visible item carries a checkbox. The reducer
 * owns the visible items, the active index, and which are selected; the engine owns the checkbox
 * glyphs, marker, and highlight. Mirrors the Rust engine's `Element::MultiChoiceList`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class MultiChoiceList implements Element
{
    public ElementKind $kind { get => ElementKind::MultiChoiceList; }

    /**
     * @param list<string> $items
     * @param list<int>    $selected indices into `$items` that are checked
     */
    public function __construct(
        public readonly string $label,
        public readonly array $items,
        public readonly int $active,
        public readonly array $selected,
    ) {
        Validation::utf8('label', $label);
        Validation::strings('items', $items);
        if ($active < 0 || ($items === [] ? $active !== 0 : $active >= count($items))) {
            throw InvalidArgument::value('active', 'must index the visible items');
        }
        Validation::indices('selected', $selected, count($items));
    }
}
