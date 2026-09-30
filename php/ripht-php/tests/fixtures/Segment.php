<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/**
 * A `JsonSerializable` whose serialized form holds two more `JsonSerializable`s, to prove
 * a crossing checks and carries what `jsonSerialize()` returns at every level.
 */
final readonly class Segment implements \JsonSerializable
{
    public function __construct(
        public Point $from,
        public Point $to,
    ) {}

    /** @return array{from: Point, to: Point} */
    public function jsonSerialize(): array
    {
        return ['from' => $this->from, 'to' => $this->to];
    }
}
