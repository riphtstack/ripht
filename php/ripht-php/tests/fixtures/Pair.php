<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/** A plain object with public properties and no `JsonSerializable`: not data a crossing carries. */
final readonly class Pair
{
    public function __construct(
        public int $left,
        public int $right,
    ) {}
}
