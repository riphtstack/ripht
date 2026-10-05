<?php

declare(strict_types=1);

namespace Ripht\Local;

/**
 * A fiber-local read or binding outside a fiber the Ripht scheduler runs: before
 * `Runtime::run`, in a loop callback, or in a user-created `\Fiber`.
 */
final class Unbound extends \LogicException
{
    public static function noFiber(): self
    {
        return new self('fiber-local storage is only reachable inside a fiber the Ripht scheduler runs');
    }
}
