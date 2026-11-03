<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Validation;

/** One table column: its header and how its cells line up. Mirrors the Rust engine's `Column`. */
final readonly class Column
{
    public function __construct(
        public string $label,
        public Align $align = Align::Start,
    ) {
        Validation::utf8('label', $label);
    }

    /** An end-aligned column, for counts and sizes. */
    public static function alignedEnd(string $label): self
    {
        return new self($label, Align::End);
    }
}
