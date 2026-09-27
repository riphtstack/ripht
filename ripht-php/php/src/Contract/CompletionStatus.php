<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * The classification of a settled Completion — one case per variant, so a
 * consumer can branch on the outcome (`$completion->status`) without an
 * `instanceof` ladder. Unbacked: it is an identity, not a wire value.
 */
enum CompletionStatus
{
    case Completed;

    case Cancelled;

    case Threw;

    case HostFault;
}
