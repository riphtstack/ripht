<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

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
    ) {}

    /** The starting state: a default value with the cursor at its end. */
    public static function initial(string $default = ''): self
    {
        return new self($default, mb_strlen($default));
    }
}
