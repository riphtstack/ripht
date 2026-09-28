<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Capability;

/**
 * A PURE (non-backed) capability enum: it has no `->value`, which is exactly why the
 * wire token is minted from `->name`. Used across the carrier stages as a real typed
 * grant, and paired with {@see NetCapability} (which also has a `Read`) to prove the
 * FQCN-prefixed token is collision-free across two enums.
 */
enum FileCapability implements Capability
{
    case Read;
    case Write;
}
