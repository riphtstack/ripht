<?php

declare(strict_types=1);

namespace Ripht\Console\Theme;

/**
 * A tool's terminal identity, injected into every prompt and render-intent: an accent ladder
 * (the chrome color rungs) and the mark glyphs. This is the ONLY product identity in the lib —
 * the render engine holds none of its own; a consumer supplies a `Brand` and the engine renders
 * with it. Mirrors the Rust engine `Brand` field-for-field (projected on the render-intent wire).
 *
 * Semantic colors and box-drawing are NOT here — they are universal, owned by the engine, so a
 * reader never has to learn a tool's palette to tell an error from a note. **`Brand` TYPE lives
 * in this lib; `Brand` VALUES are the consumer's** (e.g. consumer `Tui`).
 */
final readonly class Brand
{
    public function __construct(
        public AccentLadder $accent,
        public MarkGlyphs $marks,
    ) {}

    /**
     * The neutral placeholder brand — a usable teal accent + the engine's glyph set, matching the
     * Rust engine's `Brand::default`. Enough to run; a tool injects its own identity in practice.
     */
    public static function default(): self
    {
        return new self(
            accent: AccentLadder::default(),
            marks: MarkGlyphs::default(),
        );
    }
}
