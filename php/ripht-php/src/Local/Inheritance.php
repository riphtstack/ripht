<?php

declare(strict_types=1);

namespace Ripht\Local;

/**
 * What a fiber spawned by the scheduler receives from the fiber that spawned it.
 *
 * - `Inherit` — a `Key` keeps the value bound at spawn; a `Slot` shares the spawning
 *   fiber's cell, so a `set()` on either side is seen by both.
 * - `Snapshot` — a `Key` behaves exactly as under `Inherit` (an immutable value cannot
 *   tell a copy from a share); a `Slot` starts from the spawning fiber's value and is
 *   independent from then on.
 * - `Isolate` — a `Key` starts unbound; a `Slot` starts from its initial factory.
 */
enum Inheritance
{
    case Inherit;
    case Snapshot;
    case Isolate;
}
