<?php

declare(strict_types=1);

namespace Ripht\Console\Theme;

/**
 * The glyphs a brand draws its chrome, status markers, and prompt cursor with. Mirrors the Rust
 * engine `Brand`'s glyph pairs 1:1.
 *
 * Split by ownership (§4 of CONSOLE-SURFACE): a brand supplies these MARKERS, but the semantic
 * COLORS (green=success, red=error, …) and the box-drawing glyphs (rule/branch/divider/ellipsis)
 * are UNIVERSAL, owned by the engine, never here. So a tool can pick its own tick or spinner and
 * still have success render green.
 */
final readonly class MarkGlyphs
{
    public function __construct(
        public Glyph $wedge,    // the mark's primary glyph
        public Glyph $chevron,  // the mark's directional glyph (headings, rule lead)
        public Glyph $star,     // the mark's finished-well glyph
        public Glyph $success,  // status: finished well  (colored green by the engine)
        public Glyph $error,    // status: stopped the run (red)
        public Glyph $warn,     // status: not ignorable   (yellow)
        public Glyph $info,     // status: a note          (blue)
        public Glyph $prompt,   // the marker a prompt draws beside its question
        public Glyph $cursor,   // the insertion-point glyph a prompt draws
    ) {}

    /** The engine's own glyph set — the default a brand starts from and overrides selectively. */
    public static function default(): self
    {
        return new self(
            wedge: new Glyph("\u{25bc}", 'v'),
            chevron: new Glyph("\u{25b8}", '>'),
            star: new Glyph("\u{2726}", '*'),
            success: new Glyph("\u{2726}", '*'),
            error: new Glyph("\u{2715}", 'x'),
            warn: new Glyph("\u{25b2}", '!'),
            info: new Glyph("\u{2022}", '-'),
            prompt: new Glyph("\u{25b8}", '>'),
            cursor: new Glyph("\u{2588}", '_'),
        );
    }
}
