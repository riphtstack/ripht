<?php

declare(strict_types=1);

namespace Ripht\Console\Theme;

/**
 * One glyph in both forms: the Unicode drawing and the ASCII fallback the engine uses on a
 * terminal that can't draw the Unicode set. Mirrors the Rust engine `Brand`'s `(unicode, ascii)`
 * glyph pairs.
 */
final readonly class Glyph
{
    public function __construct(
        public string $unicode,
        public string $ascii,
    ) {}
}
