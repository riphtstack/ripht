<?php

declare(strict_types=1);

namespace Ripht\Outcome;

/**
 * WHY a unit cancelled — the scheduler knows, so it's mechanism, not policy.
 * `SiblingFault` (fault-in-parallel cancelled live siblings) is the one a
 * consumer's supervision trace especially needs to surface. `Interrupt` and
 * `Terminate` cancel the root when the host observes SIGINT or SIGTERM; like
 * `SiblingFault` they keep their name down the whole subtree. `Grace` is a
 * shield's grace running out, the only cancel a shielded unit can see from outside it.
 */
enum CancelCause
{
    /** The context's deadline elapsed. */
    case Deadline;
    /** An ancestor context was cancelled. */
    case ParentCancel;
    /** A sibling in the same parallel faulted, cancelling this one. */
    case SiblingFault;
    /** Someone called cancel(). */
    case Explicit;
    /** The process received SIGINT and the host delivered it to the scheduler. */
    case Interrupt;
    /** The process received SIGTERM and the host delivered it to the scheduler. */
    case Terminate;
    /** A shield's grace ran out (`Context::shielded`); a cancel above the shield never reads as this. */
    case Grace;
}
