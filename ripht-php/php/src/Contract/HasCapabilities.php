<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * Opt-in: a Projectable declares the capabilities it needs granted on the far
 * side to rehydrate. If the far tier's registry didn't grant one, it is Refused
 * (a value), never instantiated.
 */
interface HasCapabilities
{
    /** @return list<Capability> */
    public function requiredCapabilities(): array;
}
