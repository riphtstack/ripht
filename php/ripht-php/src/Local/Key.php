<?php

declare(strict_types=1);

namespace Ripht\Local;

use Ripht\Runtime\Scheduler;

/**
 * An immutable fiber-local value: bound for the extent of a `with()` call in the
 * current fiber, and handed to the fibers spawned during that extent as its
 * `Inheritance` says. Only code holding this object can read or bind it; there is no
 * name, registry, or enumeration.
 *
 * Declare a key once, where every reader can reach it: a namespaced constant
 * (`const REQUEST_ID = new Key(Inheritance::Inherit);`) or a property with a `new`
 * default. PHP refuses `new` in a class constant.
 *
 * Outside a fiber the Ripht scheduler runs, the key is never bound: `bound()` is false,
 * `find()` is null, and `get()` and `with()` throw `Unbound`.
 *
 * @template T
 */
final class Key
{
    private static int $minted = 0;

    private readonly int $id;

    private readonly bool $isolate;

    public function __construct(
        private(set) Inheritance $inheritance,
    ) {
        $this->id = ++self::$minted;
        $this->isolate = $inheritance === Inheritance::Isolate;
    }

    /**
     * Run `$body` with this key bound to `$value` in the current fiber, and return what
     * it returns. The previous binding (or its absence) is restored when `$body` returns
     * or throws, including a cancellation or an `Unwind`; a nested `with()` shadows this
     * one for its own extent.
     *
     * @template R
     *
     * @param T $value
     * @param callable(): R $body
     * @return R
     *
     * @throws Unbound outside a fiber the scheduler runs
     */
    public function with(mixed $value, callable $body): mixed
    {
        $bindings = Scheduler::currentBindings() ?? throw Unbound::noFiber();
        $id = $this->id;
        if ($this->isolate) {
            $had = array_key_exists($id, $bindings->isolated);
            $previous = $had ? $bindings->isolated[$id] : null;
            $bindings->isolated[$id] = $value;
            try {
                return $body();
            } finally {
                if ($had) {
                    $bindings->isolated[$id] = $previous;
                } else {
                    unset($bindings->isolated[$id]);
                }
            }
        }
        $had = array_key_exists($id, $bindings->inherited);
        $previous = $had ? $bindings->inherited[$id] : null;
        $bindings->inherited[$id] = $value;
        try {
            return $body();
        } finally {
            if ($had) {
                $bindings->inherited[$id] = $previous;
            } else {
                unset($bindings->inherited[$id]);
            }
        }
    }

    /**
     * The value bound in the current fiber.
     *
     * @return T
     *
     * @throws Unbound when nothing is bound, or outside a fiber the scheduler runs
     */
    public function get(): mixed
    {
        $bindings = Scheduler::currentBindings() ?? throw Unbound::noFiber();
        $values = $this->isolate ? $bindings->isolated : $bindings->inherited;
        if (isset($values[$this->id]) || array_key_exists($this->id, $values)) {
            /** @var T */
            return $values[$this->id];
        }

        throw Unbound::inFiber();
    }

    /**
     * The value bound in the current fiber, or null when nothing is bound or there is no
     * scheduled fiber. One lookup; never throws. A key whose values may themselves be
     * null reads `bound()` to tell the two apart.
     *
     * @return T|null
     */
    public function find(): mixed
    {
        $bindings = Scheduler::currentBindings();
        if ($bindings === null) {
            return null;
        }

        /** @var T|null */
        return ($this->isolate ? $bindings->isolated : $bindings->inherited)[$this->id] ?? null;
    }

    /** Whether the key is bound in the current fiber; false outside a scheduled fiber. */
    public function bound(): bool
    {
        $bindings = Scheduler::currentBindings();
        if ($bindings === null) {
            return false;
        }

        return array_key_exists($this->id, $this->isolate ? $bindings->isolated : $bindings->inherited);
    }
}
