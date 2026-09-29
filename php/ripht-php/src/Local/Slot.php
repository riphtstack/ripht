<?php

declare(strict_types=1);

namespace Ripht\Local;

use Ripht\Runtime\Scheduler;

/**
 * A mutable fiber-local value. Each fiber sees its own value, created on the fiber's
 * first `get()` or `set()` by calling `$initial` (so a shared initial object never leaks
 * between fibers), and a fiber spawned by the scheduler receives what its `Inheritance`
 * says:
 *
 * - `Inherit` — the child shares the spawning fiber's cell, so a `set()` on either side
 *   is seen by both. The cell exists from the spawning fiber's first touch: a child
 *   spawned before that touch starts its own cell.
 * - `Snapshot` — the child starts from the spawning fiber's current value and is
 *   independent from then on. The copy is shallow: an object value is the same object.
 * - `Isolate` — the child starts from `$initial`.
 *
 * Outside a fiber the Ripht scheduler runs, `get()` and `set()` throw `Unbound`.
 *
 * @template T
 */
final class Slot
{
    private static int $minted = 0;

    private readonly int $id;

    /**
     * @param \Closure(): T $initial
     */
    public function __construct(
        private readonly \Closure $initial,
        private(set) Inheritance $inheritance,
    ) {
        $this->id = ++self::$minted;
    }

    /**
     * The current fiber's value.
     *
     * @return T
     *
     * @throws Unbound outside a fiber the scheduler runs
     */
    public function get(): mixed
    {
        $bindings = Scheduler::currentBindings() ?? throw Unbound::noFiber();
        $id = $this->id;

        /** @var T */
        return match ($this->inheritance) {
            Inheritance::Inherit => ($bindings->sharedSlots[$id] ??= new Cell(($this->initial)()))->value,
            Inheritance::Snapshot => array_key_exists($id, $bindings->copiedSlots)
                ? $bindings->copiedSlots[$id]
                : $bindings->copiedSlots[$id] = ($this->initial)(),
            Inheritance::Isolate => array_key_exists($id, $bindings->ownSlots)
                ? $bindings->ownSlots[$id]
                : $bindings->ownSlots[$id] = ($this->initial)(),
        };
    }

    /**
     * Replace the current fiber's value (the shared cell's, under `Inherit`).
     *
     * @param T $value
     *
     * @throws Unbound outside a fiber the scheduler runs
     */
    public function set(mixed $value): void
    {
        $bindings = Scheduler::currentBindings() ?? throw Unbound::noFiber();
        $id = $this->id;
        match ($this->inheritance) {
            Inheritance::Inherit => isset($bindings->sharedSlots[$id])
                ? $bindings->sharedSlots[$id]->value = $value
                : $bindings->sharedSlots[$id] = new Cell($value),
            Inheritance::Snapshot => $bindings->copiedSlots[$id] = $value,
            Inheritance::Isolate => $bindings->ownSlots[$id] = $value,
        };
    }
}
