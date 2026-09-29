<?php

declare(strict_types=1);

namespace Ripht\Local;

/**
 * One scheduled fiber's fiber-local record, keyed by the minted id of each `Key` and
 * `Slot`. The scheduler builds one per fiber at creation and releases it when the
 * fiber's body ends, so a finished fiber that stays referenced holds no values.
 *
 * The five maps split by policy so spawning is a handful of array assignments, each
 * copy-on-write: `inherited` (`Inherit` and `Snapshot` keys) and the two inheriting
 * slot maps are handed to the child, `isolated` and `ownSlots` start empty. Handing
 * `sharedSlots` over shares its `Cell` objects, which is what makes an `Inherit` slot
 * one value across fibers; `copiedSlots` holds the values themselves, so a later `set()`
 * on either side separates them.
 *
 * The maps are public for the `Key` and `Slot` hot paths; nothing outside
 * `Ripht\Local` and the scheduler touches them.
 *
 * @internal
 */
final class Bindings
{
    /** @var array<int, mixed> */
    public array $inherited = [];

    /** @var array<int, mixed> */
    public array $isolated = [];

    /** @var array<int, Cell> */
    public array $sharedSlots = [];

    /** @var array<int, mixed> */
    public array $copiedSlots = [];

    /** @var array<int, mixed> */
    public array $ownSlots = [];

    private(set) bool $released = false;

    /** The record a new fiber starts with, given the spawning fiber's record (or none). */
    public static function spawnedFrom(?self $parent): self
    {
        $bindings = new self();
        if ($parent === null) {
            return $bindings;
        }
        $bindings->inherited = $parent->inherited;
        $bindings->sharedSlots = $parent->sharedSlots;
        $bindings->copiedSlots = $parent->copiedSlots;

        return $bindings;
    }

    /** Drop every value, once the fiber's body has ended. */
    public function release(): void
    {
        $this->inherited = [];
        $this->isolated = [];
        $this->sharedSlots = [];
        $this->copiedSlots = [];
        $this->ownSlots = [];
        $this->released = true;
    }
}
