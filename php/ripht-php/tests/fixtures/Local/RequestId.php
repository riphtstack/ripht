<?php

declare(strict_types=1);

namespace Ripht\Fixtures\Local;

use Ripht\Local\Shared;

/** An immutable request identifier, bound for a request's extent and kept by the fibers it spawns. */
final readonly class RequestId
{
    use Shared;

    public function __construct(
        public string $value,
    ) {}
}
