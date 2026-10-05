<?php

declare(strict_types=1);

namespace Ripht\Local;

use Ripht\Runtime\Scheduler;

/**
 * A fiber-local value addressed by the class that uses this trait: an instance of that class,
 * bound for the extent of a `bound()` call in the current fiber. A fiber spawned during that extent
 * keeps the instance bound at spawn, after the extent ends too; a mutable instance is the same
 * object on both sides.
 *
 * The record that holds it belongs to the scheduler of the running `Runtime`: each fiber the
 * scheduler starts gets its own, the record is released when the fiber's body ends, and every
 * record goes when the run ends. The key is `self::class`, the class that uses the trait, so an
 * abstract base that uses it gives all its subclasses one binding, and `current()` returns
 * `?self`, whichever subclass instance is bound.
 *
 * Only fibers the Ripht scheduler runs have a record: elsewhere (before `Runtime::run`, in a loop
 * callback, in a user-created `\Fiber`) every method throws `Unbound`.
 */
trait Shared
{
    /**
     * The instance bound in the current fiber, or null when none is.
     *
     * @throws Unbound outside a fiber the scheduler runs
     */
    public static function current(): ?self
    {
        $bound = (Scheduler::currentBindings() ?? throw Unbound::noFiberFor('Local\\Shared::current'))->shared[self::class] ?? null;

        return $bound instanceof self ? $bound : null;
    }

    /**
     * Run `$body` with nothing of this class bound in the current fiber, and return what it
     * returns. The previous binding is restored when `$body` returns or throws.
     *
     * @template R
     * @param \Closure(): R $body
     * @return R
     *
     * @throws Unbound outside a fiber the scheduler runs
     */
    public static function unbound(\Closure $body): mixed
    {
        $bindings = Scheduler::currentBindings() ?? throw Unbound::noFiberFor('Local\\Shared::unbound');
        $previous = $bindings->shared[self::class] ?? null;
        unset($bindings->shared[self::class]);
        try {
            return $body();
        } finally {
            if ($previous !== null) {
                $bindings->shared[self::class] = $previous;
            }
        }
    }

    /**
     * Run `$body` with this instance bound in the current fiber, and return what it returns. The
     * previous binding (or its absence) is restored when `$body` returns or throws, a
     * `CancelSignal` or an `Unwind` included; a nested `bound()` shadows this one for its extent.
     *
     * @template R
     * @param \Closure(): R $body
     * @return R
     *
     * @throws Unbound outside a fiber the scheduler runs
     */
    public function bound(\Closure $body): mixed
    {
        $bindings = Scheduler::currentBindings() ?? throw Unbound::noFiberFor('Local\\Shared::bound');
        $previous = $bindings->shared[self::class] ?? null;
        $bindings->shared[self::class] = $this;
        try {
            return $body();
        } finally {
            if ($previous !== null) {
                $bindings->shared[self::class] = $previous;
            } else {
                unset($bindings->shared[self::class]);
            }
        }
    }
}
