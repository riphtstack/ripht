<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * WHY a unit cancelled — the scheduler knows, so it's mechanism, not policy.
 * `SiblingFault` (fault-in-parallel cancelled live siblings) is the one a
 * consumer's supervision trace especially needs to surface.
 */
enum CancelCause
{
    case Deadline;      // the context's deadline elapsed
    case ParentCancel;  // an ancestor context was cancelled
    case SiblingFault;  // a sibling in the same parallel faulted, cancelling this one
    case Explicit;      // someone called cancel()
}
