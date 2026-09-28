<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;

/**
 * A determinate progress bar: a message and a completion ratio in `0.0..=1.0`. The engine clamps and
 * renders the fill, glyphs, and percentage. Mirrors the Rust engine's `Element::Progress`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Progress implements Element
{
    public ElementKind $kind { get => ElementKind::Progress; }

    public function __construct(
        public readonly string $message,
        public readonly float $ratio,
    ) {}
}
