<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * A titled list. `hidden` counts items left out of this render. Mirrors the Rust engine's
 * `Element::Listing`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Listing implements Element
{
    public ElementKind $kind { get => ElementKind::Listing; }

    /** @param list<Text> $items */
    public function __construct(
        public readonly array $items,
        public readonly ?string $title = null,
        public readonly int $hidden = 0,
    ) {
        Validation::instances('items', $items, Text::class);
        Validation::nullableUtf8('title', $title);
        if ($hidden < 0) {
            throw InvalidArgument::value('hidden', 'must be nonnegative');
        }
    }
}
