<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/**
 * One piece of text, and whether it is primary or incidental. `muted` marks incidental
 * detail — a path, a duration, a count — as visual emphasis rather than a second severity
 * level. Mirrors the Rust engine's `Text`. Control characters are neutralized by the
 * engine as the element leaves for output, so a consumer never has to pre-scrub.
 */
final readonly class Text
{
    public function __construct(
        public string $text,
        public bool $muted = false,
    ) {}

    /** Incidental, de-emphasized text (a path, a timing, a count). */
    public static function muted(string $text): self
    {
        return new self($text, muted: true);
    }
}
