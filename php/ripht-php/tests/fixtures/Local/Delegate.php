<?php

declare(strict_types=1);

namespace Ripht\Fixtures\Local;

use Ripht\Local\Shared;

/** A principal that uses the trait again, so it is bound under its own key, apart from `Principal`'s. */
final readonly class Delegate extends Principal
{
    use Shared;
}
