<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Validation;

/**
 * One line about one thing: what it was, how it went, and an optional secondary detail.
 * `emphasis` decides how far the tone reaches into the line. Mirrors the Rust engine's
 * `Element::Status`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Status implements Element
{
    public ElementKind $kind { get => ElementKind::Status; }

    public function __construct(
        public readonly Tone $tone,
        public readonly string $subject,
        public readonly ?string $detail = null,
        public readonly StatusEmphasis $emphasis = StatusEmphasis::Marker,
    ) {
        Validation::utf8('subject', $subject);
        Validation::nullableUtf8('detail', $detail);
    }
}
