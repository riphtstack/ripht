<?php

declare(strict_types=1);

namespace Ripht\Fixtures\Local;

use Ripht\Local\Shared;

/** A mutable list of entries that a fiber and the fibers it spawns append to as one object. */
final class Trail
{
    use Shared;

    /** @var list<string> */
    private(set) array $entries = [];

    public function add(string $entry): void
    {
        $this->entries[] = $entry;
    }
}
