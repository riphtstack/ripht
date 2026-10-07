<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Validation;

/**
 * An animated spinner: a message only. The engine owns the glyph set and the clock, so a spinner rendered
 * once keeps turning while PHP is busy. Mirrors the Rust engine's `Element::Spinner`.
 *
 * Not a `readonly class` — the `$kind` tag is a virtual property hook; each stored property is `readonly`.
 */
final class Spinner implements Element
{
    public ElementKind $kind { get => ElementKind::Spinner; }

    public function __construct(public readonly string $message)
    {
        Validation::utf8('message', $message);
    }
}
