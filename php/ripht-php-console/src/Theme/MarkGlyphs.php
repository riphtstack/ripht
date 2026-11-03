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
    /**
     * @param Glyph $wedge Primary mark glyph
     * @param Glyph $chevron Directional glyph for headings and rules
     * @param Glyph $star Finished-well glyph
     * @param Glyph $success Successful status glyph
     * @param Glyph $error Failed status glyph
     * @param Glyph $warn Warning status glyph
     * @param Glyph $info Informational status glyph
     * @param Glyph $prompt Prompt marker glyph
     * @param Glyph $cursor Prompt insertion-point glyph
     */
    public function __construct(
        public Glyph $wedge,
        public Glyph $chevron,
        public Glyph $star,
        public Glyph $success,
        public Glyph $error,
        public Glyph $warn,
        public Glyph $info,
        public Glyph $prompt,
        public Glyph $cursor,
    ) {
    }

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
