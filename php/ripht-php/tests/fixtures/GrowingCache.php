<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/** A static list the growing boot fixture appends to on every env build. */
final class GrowingCache
{
    /** @var list<string> */
    public static array $seen = [];
}
