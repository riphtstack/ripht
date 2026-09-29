<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;

/**
 * An animated spinner: a message and a monotonic frame counter. Reified state only — the engine owns
 * the frame glyph set and renders `frame` modulo its length. Mirrors the Rust engine's
 * `Element::Spinner`.
 *
 * Not a `readonly class` — the `$kind` tag is a virtual property hook; each stored property is `readonly`.
 */
final class Spinner implements Element
{
    public ElementKind $kind { get => ElementKind::Spinner; }

    public function __construct(
        public readonly string $message,
        public readonly int $frame,
    ) {}
}
