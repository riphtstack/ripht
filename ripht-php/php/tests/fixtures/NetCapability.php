<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Capability;

/**
 * A BACKED capability enum whose case name (`Read`) deliberately differs from its
 * scalar value (`net.read`). It proves two things: the wire token is minted from the
 * case NAME (`...NetCapability::Read`), not the backing value; and its `Read` collides
 * by name with {@see FileCapability}'s `Read` yet produces a DISTINCT token because of
 * the FQCN prefix — so a grant of one never satisfies a requirement of the other.
 */
enum NetCapability: string implements Capability
{
    case Read = 'net.read';
    case Connect = 'net.connect';
}
