<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * A single-choice list: a label, the already-filtered visible items, the active index into them, and
 * the current filter text (shown in the header). The reducer owns which items match + the active
 * index; the engine owns the marker, highlight, and layout. Mirrors the Rust engine's
 * `Element::ChoiceList`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class ChoiceList implements Element
{
    public ElementKind $kind { get => ElementKind::ChoiceList; }

    /** @param list<string> $items */
    public function __construct(
        public readonly string $label,
        public readonly array $items,
        public readonly int $active,
        public readonly ?string $filter = null,
    ) {
        Validation::utf8('label', $label);
        Validation::strings('items', $items);
        if ($filter !== null) {
            Validation::utf8('filter', $filter);
        }
        if ($active < 0 || ($items === [] ? $active !== 0 : $active >= count($items))) {
            throw InvalidArgument::value('active', 'must index the visible items');
        }
    }
}
