<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * A block of name-and-value pairs, with an optional title. Mirrors the Rust engine's
 * `Element::Facts` (`Vec<(String, Text)>`): each row is a `[label, value]` pair.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Facts implements Element
{
    public ElementKind $kind { get => ElementKind::Facts; }

    /** @param list<array{string, Text}> $rows */
    public function __construct(
        public readonly array $rows,
        public readonly ?string $title = null,
    ) {
        if (!array_is_list($rows)) {
            throw InvalidArgument::value('rows', 'must be a list of label and Text pairs');
        }
        foreach ($rows as $row) {
            if (
                !is_array($row) || !array_is_list($row) || count($row) !== 2
                || !is_string($row[0]) || !$row[1] instanceof Text
            ) {
                throw InvalidArgument::value('rows', 'must contain only label and Text pairs');
            }
            Validation::utf8('row label', $row[0]);
        }
        Validation::nullableUtf8('title', $title);
    }
}
