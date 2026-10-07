<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Validation;

/**
 * One option in a {@see Select} or {@see MultiSelect}: a display label and the value it stands for.
 * The prompt shows labels and returns values, so `Select<T>` returns the chosen `T` (not the wrapper)
 * and the consumer never unwraps.
 *
 * @template T
 */
final readonly class Choice
{
    /** @param T $value */
    public function __construct(
        public string $label,
        public mixed $value,
    ) {
        Validation::utf8('choice label', $label);
    }
}
