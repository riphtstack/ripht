<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

/** The interaction state of a {@see Confirm}: the current choice and whether it has settled. */
final readonly class ConfirmState
{
    public function __construct(
        public bool $value,
        public bool $submitted = false,
        public bool $aborted = false,
    ) {
    }
}
