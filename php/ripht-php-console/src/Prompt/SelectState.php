<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * The interaction state of a {@see Select}/{@see MultiSelect}: the active row (indexed into the
 * FILTERED view), the current filter text, and whether it has settled. Changing the filter resets the
 * active row to the top.
 */
final readonly class SelectState
{
    public function __construct(
        public int $active = 0,
        public string $filter = '',
        public bool $submitted = false,
        public bool $aborted = false,
    ) {
        if ($active < 0) {
            throw InvalidArgument::value('active', 'must be nonnegative');
        }
        Validation::utf8('filter', $filter);
    }
}
