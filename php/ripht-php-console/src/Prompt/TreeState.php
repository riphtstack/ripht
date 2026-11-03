<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * The interaction state of a {@see Tree}: the active visible row and the set of expanded node ids
 * (stable dotted paths, e.g. `0.1`). Which nodes are visible is derived from the expanded set, so the
 * state stays small and the flattening is recomputed per frame. Immutable.
 */
final readonly class TreeState
{
    /** @param list<string> $expanded ids of expanded nodes */
    public function __construct(
        public int $cursor = 0,
        public array $expanded = [],
        public bool $submitted = false,
        public bool $aborted = false,
    ) {
        if ($cursor < 0) {
            throw InvalidArgument::value('cursor', 'must be nonnegative');
        }
        Validation::strings('expanded', $expanded);
        foreach ($expanded as $id) {
            if (preg_match('/^\d+(?:\.\d+)*$/D', $id) !== 1) {
                throw InvalidArgument::value('expanded', 'must contain only dotted numeric node ids');
            }
        }
        if (count(array_unique($expanded)) !== count($expanded)) {
            throw InvalidArgument::value('expanded', 'must not contain duplicate node ids');
        }
    }
}
