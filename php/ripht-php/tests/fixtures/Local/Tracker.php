<?php

declare(strict_types=1);

namespace Ripht\Fixtures\Local;

use Ripht\Local\Unshared;

/** A mutable per-fiber record of entries; a spawned fiber starts without one. */
final class Tracker
{
    use Unshared;

    /** @var list<string> */
    private(set) array $entries = [];

    public function add(string $entry): void
    {
        $this->entries[] = $entry;
    }
}
