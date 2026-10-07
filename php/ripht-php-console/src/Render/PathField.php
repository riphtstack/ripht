<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * A path input: a text field plus completion suggestions the reducer computed, shown beneath it.
 * Mirrors the Rust engine's `Element::PathField`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class PathField implements Element
{
    public ElementKind $kind { get => ElementKind::PathField; }

    /** @param list<string> $completions */
    public function __construct(
        public readonly string $label,
        public readonly string $value,
        public readonly int $cursor,
        public readonly array $completions = [],
    ) {
        Validation::utf8('label', $label);
        Validation::utf8('value', $value);
        Validation::strings('completions', $completions);
        if ($cursor < 0 || $cursor > mb_strlen($value, 'UTF-8')) {
            throw InvalidArgument::value('cursor', 'must index the value');
        }
    }
}
