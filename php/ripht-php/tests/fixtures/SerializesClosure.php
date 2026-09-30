<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/** A `JsonSerializable` whose serialized form is a closure, which no crossing can carry. */
final readonly class SerializesClosure implements \JsonSerializable
{
    public function jsonSerialize(): \Closure
    {
        return static fn (): int => 1;
    }
}
