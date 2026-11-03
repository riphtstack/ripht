<?php

declare(strict_types=1);

namespace Ripht\Console\Theme;

/**
 * The three chrome rungs for one terminal background: the rule down the left (quietest), the
 * mark (headings and fact names), and the accent (whatever is happening right now, brightest).
 * Mirrors one ground's slice of the Rust engine `Brand`'s `[Rule, Mark, Accent]` ladder. The
 * engine climbs prominence in this order, so a brand keeps `rule` quieter than `accent`.
 */
final readonly class GroundRamp
{
    public function __construct(
        public Swatch $rule,
        public Swatch $mark,
        public Swatch $accent,
    ) {
    }
}
