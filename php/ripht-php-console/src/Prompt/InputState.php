<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * The interaction state of a text input: the value, the cursor (a CODE-POINT index, matching the Rust
 * renderer — the runtime has mbstring, not intl, so both sides count code points), and whether the
 * input has settled (submitted or aborted). Immutable — the reducer returns a new one per event.
 */
final readonly class InputState
{
    public function __construct(
        public string $value,
        public int $cursor,
        public bool $submitted = false,
        public bool $aborted = false,
    ) {
        Validation::utf8('input value', $value);
        if ($cursor < 0 || $cursor > mb_strlen($value, 'UTF-8')) {
            throw InvalidArgument::value('cursor', 'must index the input value');
        }
    }

    /** The starting state: a default value with the cursor at its end. */
    public static function initial(string $default = ''): self
    {
        return new self($default, mb_strlen($default, 'UTF-8'));
    }
}
