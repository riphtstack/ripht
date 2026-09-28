<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * THEMING — injecting a Brand, non-Consumer. A tool supplies its own accent ladder and mark glyphs; the
 * engine renders every prompt and report with them. Semantic COLORS (green=success) and box-drawing
 * stay engine-owned — a brand is chrome + markers only, never a hex for a verdict. Runnable now: this
 * just constructs a Brand and reads it back.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/theming.php
 *   composer -d php run example:theming
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Theme\AccentLadder;
use Ripht\Console\Theme\Brand;
use Ripht\Console\Theme\Glyph;
use Ripht\Console\Theme\GroundRamp;
use Ripht\Console\Theme\MarkGlyphs;
use Ripht\Console\Theme\Swatch;

/**
 * @return array{accent_dark_mark: string, accent_light_mark: string, prompt_glyph: string, success_glyph: string, cursor_glyph: string}
 */
function theming_demo(): array
{
    // An indigo brand — hand-tuned rungs per ground, its own marker glyphs.
    $brand = new Brand(
        accent: new AccentLadder(
            dark: new GroundRamp(
                rule: new Swatch(0x4B4B8F, 60),
                mark: new Swatch(0x8787D7, 104),
                accent: new Swatch(0xAFAFFF, 147),
            ),
            light: new GroundRamp(
                rule: new Swatch(0x4B4B8F, 60),
                mark: new Swatch(0x5F5FAF, 61),
                accent: new Swatch(0x2E2E5C, 17),
            ),
        ),
        marks: new MarkGlyphs(
            wedge: new Glyph("\u{25c6}", '#'),
            chevron: new Glyph("\u{276f}", '>'),
            star: new Glyph("\u{2605}", '*'),
            success: new Glyph("\u{2714}", '+'),
            error: new Glyph("\u{2718}", 'x'),
            warn: new Glyph("\u{25b2}", '!'),
            info: new Glyph("\u{2022}", '-'),
            prompt: new Glyph("\u{276f}", '>'),
            cursor: new Glyph("\u{258f}", '|'),
        ),
    );

    return [
        'accent_dark_mark' => sprintf('#%06X', $brand->accent->dark->mark->rgb),
        'accent_light_mark' => sprintf('#%06X', $brand->accent->light->mark->rgb),
        'prompt_glyph' => $brand->marks->prompt->unicode,
        'success_glyph' => $brand->marks->success->unicode,
        'cursor_glyph' => $brand->marks->cursor->unicode,
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(theming_demo(), JSON_PRETTY_PRINT), "\n";
}
