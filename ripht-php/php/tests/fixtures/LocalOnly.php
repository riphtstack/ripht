<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Projectable;
use Ripht\Contract\ScopeCarrier;

/** A Projectable carrier that refuses to cross — the parent-side fast-refuse demo. */
final readonly class LocalOnly implements Projectable, ScopeCarrier
{
    public function crossesFork(): bool
    {
        return false;
    }
}
