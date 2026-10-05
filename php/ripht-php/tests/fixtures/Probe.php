<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Local\Shared;

/** The fiber-local value a caller binds before crossing a process with `runProcess`. */
final readonly class Probe
{
    use Shared;

    public function __construct(
        public string $label,
    ) {}
}
