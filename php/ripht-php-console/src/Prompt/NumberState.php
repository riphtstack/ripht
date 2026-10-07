<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Validation;

/**
 * The interaction state of a {@see Number}: the value AS TEXT (so partial/edited input and `-`/`.`
 * are representable without float-repr surprises) and whether it has settled. Immutable.
 */
final readonly class NumberState
{
    public function __construct(
        public string $value,
        public bool $submitted = false,
        public bool $aborted = false,
    ) {
        Validation::utf8('number value', $value);
    }
}
