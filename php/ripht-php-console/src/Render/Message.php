<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Validation;

/**
 * Something addressed to the person running the command, with an optional next step — the
 * `hint` is where "here is the command you want" belongs. Mirrors the Rust engine's
 * `Element::Message`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Message implements Element
{
    public ElementKind $kind { get => ElementKind::Message; }

    public function __construct(
        public readonly Tone $tone,
        public readonly string $text,
        public readonly ?string $hint = null,
    ) {
        Validation::utf8('text', $text);
        Validation::nullableUtf8('hint', $hint);
    }
}
