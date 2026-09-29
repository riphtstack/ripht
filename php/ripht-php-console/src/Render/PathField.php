<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;

/**
 * A path input: a text field plus completion suggestions the reducer computed, shown beneath it.
 * Mirrors the Rust engine's `Element::PathField`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class PathField implements Element
{
    public ElementKind $kind { get => ElementKind::PathField; }

    /** @param list<string> $completions */
    public function __construct(
        public readonly string $label,
        public readonly string $value,
        public readonly int $cursor,
        public readonly array $completions = [],
    ) {}
}
