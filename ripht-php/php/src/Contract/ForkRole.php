<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * Whether a process is the original root or a spawned fork child. Part of the
 * IDENTITY tier: it DIFFERS parent→child, so a `Comproot` must never branch on it
 * (base `Env` would diverge across the fork). The fork machinery reads it to route
 * a child into running the far work rather than the root program.
 */
enum ForkRole
{
    case Root;
    case ForkedChild;
}
