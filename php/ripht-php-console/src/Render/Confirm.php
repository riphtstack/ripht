<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Validation;

/**
 * A yes/no confirmation: a label and the current boolean choice. The engine draws both options with
 * the chosen one accented. Mirrors the Rust engine's `Element::Confirm`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Confirm implements Element
{
    public ElementKind $kind { get => ElementKind::Confirm; }

    public function __construct(
        public readonly string $label,
        public readonly bool $value,
    ) {
        Validation::utf8('label', $label);
    }
}
