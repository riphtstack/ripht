<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Validation;

/**
 * A heading line, at a {@see Level}. Mirrors the Rust engine's `Element::Heading`.
 *
 * Not a `readonly class` — the `$kind` tag is a virtual property hook and PHP forbids
 * hooks on readonly, so each stored property is `readonly` on its own (the pattern every
 * sealed variant in Ripht uses).
 */
final class Heading implements Element
{
    public ElementKind $kind { get => ElementKind::Heading; }

    public function __construct(
        public readonly string $text,
        public readonly Level $level,
    ) {
        Validation::utf8('text', $text);
    }
}
