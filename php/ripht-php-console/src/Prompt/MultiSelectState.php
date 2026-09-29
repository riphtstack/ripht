<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

/**
 * The interaction state of a {@see MultiSelect}: the active row (into the filtered view), the filter,
 * and the set of selected ORIGINAL choice indices — original, not filtered, so narrowing the list
 * never drops a selection. Immutable.
 */
final readonly class MultiSelectState
{
    /** @param list<int> $selected original choice indices that are checked */
    public function __construct(
        public int $active = 0,
        public string $filter = '',
        public array $selected = [],
        public bool $submitted = false,
        public bool $aborted = false,
    ) {}
}
