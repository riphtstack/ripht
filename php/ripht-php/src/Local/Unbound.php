<?php

declare(strict_types=1);

namespace Ripht\Local;

/**
 * An operation that needs a fiber the Ripht scheduler runs, called outside one: before
 * `Runtime::run`, in a loop callback, in the root's teardown, or in a user-created `\Fiber`.
 * Fiber-local storage and `Context::shielded` refuse this way.
 */
final class Unbound extends \LogicException
{
    /** @param string $operation what was called, named for the message (`Context::shielded`) */
    public static function noFiberFor(string $operation): self
    {
        return new self("{$operation} runs only inside a fiber the Ripht scheduler runs");
    }
}
