<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * Marker: a type that MAY cross a boundary. `Wire::project` reflects its
 * constructor arguments by name into versioned inert data; `Registry::rehydrate`
 * rebuilds it by name on the far side (gated). Ctor args must be wire-safe
 * (scalars/arrays). Any type opts in — this is general; it knows nothing about
 * Units, outcomes, or any framework concept.
 */
interface Projectable {}
