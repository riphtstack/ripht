<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Projectable;
use Ripht\Contract\ScopeCarrier;

/** A named override that DOES cross a fork: a Projectable carrier the app's env merges. */
final readonly class Note implements Projectable, ScopeCarrier
{
    public function __construct(
        public string $text,
    ) {}

    public function crossesFork(): bool
    {
        return true;
    }
}
