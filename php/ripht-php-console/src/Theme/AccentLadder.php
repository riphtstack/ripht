<?php

declare(strict_types=1);

namespace Ripht\Console\Theme;

/**
 * A brand's accent ladder: the rule/mark/accent rungs given for each terminal background, so the
 * engine picks the right ramp once it detects a dark or light ground. Mirrors the Rust engine
 * `Brand`'s `dark_rgb`/`light_rgb`/`dark_indexed`/`light_indexed`. The rungs are hand-tuned
 * per ground (a brand hue steps differently up a dark screen than down a light one), not derived.
 */
final readonly class AccentLadder
{
    public function __construct(
        public GroundRamp $dark,
        public GroundRamp $light,
    ) {
    }

    /**
     * The neutral teal placeholder — a usable accent distinct from the reserved four semantic
     * colors, matching the Rust engine's `Brand::default`. A tool replaces it with its own.
     */
    public static function default(): self
    {
        return new self(
            dark: new GroundRamp(
                rule: new Swatch(0x2F6E78, 30),
                mark: new Swatch(0x3C9AA8, 37),
                accent: new Swatch(0x5FC8D6, 80),
            ),
            light: new GroundRamp(
                rule: new Swatch(0x2F6E78, 30),
                mark: new Swatch(0x1F5B64, 23),
                accent: new Swatch(0x144249, 24),
            ),
        );
    }
}
