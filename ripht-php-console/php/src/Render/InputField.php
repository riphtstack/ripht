<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;

/**
 * A single-line text input: a label and the value with a cursor character-index. When `mask` is set
 * the engine substitutes a mask glyph per character (a password). Mirrors the Rust engine's
 * `Element::InputField`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class InputField implements Element
{
    public ElementKind $kind { get => ElementKind::InputField; }

    public function __construct(
        public readonly string $label,
        public readonly string $value,
        public readonly int $cursor,
        public readonly bool $mask = false,
    ) {}
}
