<?php

declare(strict_types=1);

namespace Ripht\Console\Theme;

use Ripht\Console\Exception\InvalidArgument;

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
    ) {
        self::validateUnicode($unicode);
        self::validateAscii($ascii);
    }

    private static function validateUnicode(string $glyph): void
    {
        $bytes = strlen($glyph);
        if (
            $bytes === 0
            || $bytes > 32
            || !mb_check_encoding($glyph, 'UTF-8')
            || preg_match('/[\p{Cc}\s]/u', $glyph) === 1
            || preg_match('/^\X$/uD', $glyph) !== 1
            || mb_strwidth($glyph, 'UTF-8') !== 1
        ) {
            throw InvalidArgument::value('unicode', 'must be one printable, one-column grapheme of 1 to 32 bytes');
        }
    }

    private static function validateAscii(string $glyph): void
    {
        if (strlen($glyph) !== 1 || ord($glyph) < 0x21 || ord($glyph) > 0x7E) {
            throw InvalidArgument::value('ascii', 'must be one printable ASCII byte');
        }
    }
}
