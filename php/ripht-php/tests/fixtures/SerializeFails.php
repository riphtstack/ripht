<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/** A `JsonSerializable` whose `jsonSerialize()` throws, so its value has no serialized form. */
final readonly class SerializeFails implements \JsonSerializable
{
    public function jsonSerialize(): never
    {
        throw new \RuntimeException('no serialized form');
    }
}
