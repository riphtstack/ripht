<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * A number field: a label and the value as entered, with optional bounds shown as a hint. The reducer
 * owns the value text and stepping/validation; the engine draws the label, value, and a muted bounds
 * hint. Mirrors the Rust engine's `Element::NumberField`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class NumberField implements Element
{
    public ElementKind $kind { get => ElementKind::NumberField; }

    public function __construct(
        public readonly string $label,
        public readonly string $value,
        public readonly ?float $min = null,
        public readonly ?float $max = null,
        public readonly ?float $step = null,
    ) {
        Validation::utf8('label', $label);
        Validation::utf8('value', $value);
        foreach (['min' => $min, 'max' => $max, 'step' => $step] as $name => $number) {
            if ($number !== null && !is_finite($number)) {
                throw InvalidArgument::value($name, 'must be finite');
            }
        }
        if ($min !== null && $max !== null && $min > $max) {
            throw InvalidArgument::value('min', 'must not exceed max');
        }
        if ($step !== null && $step <= 0.0) {
            throw InvalidArgument::value('step', 'must be greater than zero');
        }
    }
}
