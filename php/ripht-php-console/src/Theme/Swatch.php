<?php

declare(strict_types=1);

namespace Ripht\Console\Theme;

use Ripht\Console\Exception\InvalidArgument;

/**
 * One accent color: a 24-bit truecolor value and the xterm-256 index the engine falls back
 * to on a 256-color terminal. Mirrors one entry of the Rust engine `Brand`'s `*_rgb` +
 * `*_indexed` arrays. At the 16-color floor the engine drops accent color entirely (dim/bold),
 * so no 16-color field is carried.
 */
final readonly class Swatch
{
    /**
     * @param int $rgb     packed 24-bit color, `0xRRGGBB`
     * @param int $indexed xterm-256 palette index (0–255) nearest `$rgb`
     */
    public function __construct(
        public int $rgb,
        public int $indexed,
    ) {
        if ($rgb < 0 || $rgb > 0xFFFFFF) {
            throw InvalidArgument::value('rgb', 'must be between 0 and 0xFFFFFF');
        }
        if ($indexed < 0 || $indexed > 255) {
            throw InvalidArgument::value('indexed', 'must be between 0 and 255');
        }
    }
}
