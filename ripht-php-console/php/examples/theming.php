<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * THEMING — a Brand plus the chrome it drives, non-Consumer. A tool supplies its own accent ladder and
 * mark glyphs; the engine renders every prompt and report with them. Semantic COLORS (green=success)
 * and box-drawing stay engine-owned — a brand is chrome + markers only, never a hex for a verdict.
 *
 * The Brand is injected into the engine at the capability seam ({@see \Ripht\Console\Contract\Console::brand()},
 * wired at Phase 3), not carried on the render-intent wire — so through this dev transport the engine
 * draws the chrome showcase with its own default brand. The Facts block below reads back the custom
 * brand's configured values so you can see what a consumer supplies.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/theming.php
 *   composer -d php run example:theming
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\Facts;
use Ripht\Console\Render\Heading;
use Ripht\Console\Render\Level;
use Ripht\Console\Render\Rule;
use Ripht\Console\Render\RuleStatus;
use Ripht\Console\Render\Status;
use Ripht\Console\Render\Text;
use Ripht\Console\Render\Tone;
use Ripht\Console\Theme\AccentLadder;
use Ripht\Console\Theme\Brand;
use Ripht\Console\Theme\Glyph;
use Ripht\Console\Theme\GroundRamp;
use Ripht\Console\Theme\MarkGlyphs;
use Ripht\Console\Theme\Swatch;

/**
 * @return list<Element>
 */
function theming_demo(): array
{
    // An indigo brand — hand-tuned rungs per ground, its own marker glyphs. This is what a consumer
    // builds and injects (Brand VALUES are the consumer's; the type is the lib's).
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
        new Heading('Theme', Level::Title),
        new Facts([
            ['accent (dark)', new Text(sprintf('#%06X', $brand->accent->dark->mark->rgb))],
            ['accent (light)', new Text(sprintf('#%06X', $brand->accent->light->mark->rgb))],
            ['prompt glyph', new Text($brand->marks->prompt->unicode)],
            ['success glyph', new Text($brand->marks->success->unicode)],
            ['cursor glyph', new Text($brand->marks->cursor->unicode)],
        ], 'custom brand'),
        // Chrome the theme system draws — one status per verdict, then a rule.
        new Status(Tone::Success, 'built'),
        new Status(Tone::Info, 'coherent prefix'),
        new Status(Tone::Warn, '1 extension out of date'),
        new Status(Tone::Error, 'no generation selected'),
        new Rule(new RuleStatus(Tone::Success, '3 checks passed')),
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(theming_demo());
}
