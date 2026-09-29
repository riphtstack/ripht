<?php

declare(strict_types=1);

namespace Ripht\Local;

/**
 * The box an `Inherit` slot's value lives in. Fibers that share a cell hold the same
 * object, so a `set()` through one is read through every other.
 *
 * @internal
 */
final class Cell
{
    public function __construct(
        public mixed $value,
    ) {}
}
