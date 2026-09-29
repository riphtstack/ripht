<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;

/**
 * A block of name-and-value pairs, with an optional title. Mirrors the Rust engine's
 * `Element::Facts` (`Vec<(String, Text)>`): each row is a `[label, value]` pair.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Facts implements Element
{
    public ElementKind $kind { get => ElementKind::Facts; }

    /** @param list<array{string, Text}> $rows */
    public function __construct(
        public readonly array $rows,
        public readonly ?string $title = null,
    ) {}
}
