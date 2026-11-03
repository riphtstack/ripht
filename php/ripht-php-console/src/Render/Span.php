<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Validation;

/** One styled part of a {@see Text}: its text, and the role it is drawn in. */
final readonly class Span
{
    public function __construct(
        public string $text,
        public Role $role,
    ) {
        Validation::utf8('text', $text);
    }
}
