<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * A single-line text input: a label and the value with a cursor character-index. When `mask` is set,
 * PHP sends one mask glyph per character instead of the value. Mirrors the Rust engine's
 * `Element::InputField`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class InputField implements Element
{
    public ElementKind $kind { get => ElementKind::InputField; }

    public function __construct(
        public readonly string $label,
        public readonly string $value,
        public readonly int $cursor,
        public readonly bool $mask = false,
    ) {
        Validation::utf8('label', $label);
        Validation::utf8('value', $value);
        if ($cursor < 0 || $cursor > mb_strlen($value, 'UTF-8')) {
            throw InvalidArgument::value('cursor', 'must index the value');
        }
    }
}
