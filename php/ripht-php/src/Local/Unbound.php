<?php

declare(strict_types=1);

namespace Ripht\Local;

/**
 * A fiber-local read or write that has nothing to act on: a `Key` read with no binding
 * in the current fiber, or any `with()`/`get()`/`set()` outside a fiber the Ripht
 * scheduler runs (before `Runtime::run`, a loop callback, a user-created `\Fiber`).
 */
final class Unbound extends \LogicException
{
    public static function inFiber(): self
    {
        return new self('the key has no binding in the current fiber');
    }

    public static function noFiber(): self
    {
        return new self('fiber-local storage is only reachable inside a fiber the Ripht scheduler runs');
    }
}
