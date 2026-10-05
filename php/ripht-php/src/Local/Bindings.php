<?php

declare(strict_types=1);

namespace Ripht\Local;

/**
 * One scheduled fiber's fiber-local record: the instance bound for each class that uses `Shared`
 * or `Unshared`, keyed by that class. The scheduler builds one per fiber at creation and releases
 * it when the fiber's body ends, so a finished fiber that stays referenced holds no values.
 *
 * A spawned fiber's record starts with the spawning fiber's `shared` map, a copy-on-write array
 * copy, and an empty `unshared` map.
 *
 * The maps are public for the traits' hot paths; nothing outside `Ripht\Local` and the scheduler
 * touches them.
 *
 * @internal
 */
final class Bindings
{
    /** @var array<class-string, object> */
    public array $shared = [];

    /** @var array<class-string, object> */
    public array $unshared = [];

    private(set) bool $released = false;

    /** The record a new fiber starts with, given the spawning fiber's record (or none). */
    public static function spawnedFrom(?self $parent): self
    {
        $bindings = new self();
        if ($parent !== null) {
            $bindings->shared = $parent->shared;
        }

        return $bindings;
    }

    /** Drop every value, once the fiber's body has ended. */
    public function release(): void
    {
        $this->shared = [];
        $this->unshared = [];
        $this->released = true;
    }
}
