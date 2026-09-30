<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/** A `JsonSerializable` a unit returns inside an array, to prove it crosses back as its serialized form. */
final readonly class Point implements \JsonSerializable
{
    public function __construct(
        public int $x,
        public int $y,
    ) {}

    /** @return array{x: int, y: int} */
    public function jsonSerialize(): array
    {
        return ['x' => $this->x, 'y' => $this->y];
    }
}
