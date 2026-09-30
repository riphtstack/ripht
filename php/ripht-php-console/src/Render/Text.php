<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Native\ConsoleFault;

/**
 * One piece of text, and whether it is primary or incidental. `muted` marks incidental
 * detail — a path, a duration, a count — as visual emphasis rather than a second severity
 * level. Mirrors the Rust engine's `Text`. Control characters are neutralized by the
 * engine as the element leaves for output, so a consumer never has to pre-scrub.
 *
 * Styled text is a list of {@see Span}s, each drawn in its own {@see Role}; `$text` is then every
 * span's text in order, so the text reads the same whatever its styling. Plain text has no spans.
 */
final readonly class Text
{
    /** @param list<Span> $spans */
    public function __construct(
        public string $text,
        public bool $muted = false,
        public array $spans = [],
    ) {}

    /** Incidental, de-emphasized text (a path, a timing, a count). */
    public static function muted(string $text): self
    {
        return new self($text, muted: true);
    }

    /**
     * Text made of parts, each drawn in its own role.
     *
     * @param list<Span> $spans
     */
    public static function spans(array $spans): self
    {
        return new self(implode('', array_map(static fn (Span $span): string => $span->text, $spans)), spans: $spans);
    }

    /**
     * Styled text from markup: `[accent]desk[/] [muted]3 open[/]`. A tag names a {@see Role} by its
     * token, `[/]` ends it, and `[[` is a literal `[`. Roles do not nest. Parsed once, here, into the
     * same value {@see self::spans()} builds; a string with no `[` is plain text and is not parsed.
     *
     * @throws ConsoleFault on an unknown role, a nested or unclosed role, or an unmatched `[/]`
     */
    public static function markup(string $markup): self
    {
        if (!str_contains($markup, '[')) {
            return new self($markup);
        }

        $spans = [];
        $role = null;
        $buffer = '';
        $length = strlen($markup);
        $at = 0;
        while ($at < $length) {
            $open = strpos($markup, '[', $at);
            if ($open === false) {
                $buffer .= substr($markup, $at);
                break;
            }
            $buffer .= substr($markup, $at, $open - $at);
            if (($markup[$open + 1] ?? '') === '[') {
                $buffer .= '[';
                $at = $open + 2;
                continue;
            }
            $close = strpos($markup, ']', $open);
            if ($close === false) {
                throw ConsoleFault::badMarkup('a [ with no closing ]');
            }
            $tag = substr($markup, $open + 1, $close - $open - 1);
            $at = $close + 1;

            if ($tag === '/') {
                if ($role === null) {
                    throw ConsoleFault::badMarkup('a [/] with no open role');
                }
                $spans = self::withPart($spans, $buffer, $role);
                $buffer = '';
                $role = null;
                continue;
            }
            if ($role !== null) {
                throw ConsoleFault::badMarkup('roles do not nest');
            }
            $spans = self::withPart($spans, $buffer, Role::Plain);
            $buffer = '';
            $role = Role::tryFrom($tag) ?? throw ConsoleFault::badMarkup("unknown role [{$tag}]");
        }
        if ($role !== null) {
            throw ConsoleFault::badMarkup("an unclosed [{$role->value}]");
        }
        $spans = self::withPart($spans, $buffer, Role::Plain);

        foreach ($spans as $span) {
            if ($span->role !== Role::Plain) {
                return self::spans($spans);
            }
        }

        return new self(implode('', array_map(static fn (Span $span): string => $span->text, $spans)));
    }

    /**
     * `$spans` with one more part, unless the part is empty.
     *
     * @param list<Span> $spans
     * @return list<Span>
     */
    private static function withPart(array $spans, string $text, Role $role): array
    {
        if ($text !== '') {
            $spans[] = new Span($text, $role);
        }

        return $spans;
    }
}
