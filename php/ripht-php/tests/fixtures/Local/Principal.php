<?php

declare(strict_types=1);

namespace Ripht\Fixtures\Local;

use Ripht\Local\Shared;

/** The acting party, whichever kind it is: every subclass shares this class's one binding. */
abstract readonly class Principal
{
    use Shared;

    public function __construct(
        public string $name,
    ) {}
}
