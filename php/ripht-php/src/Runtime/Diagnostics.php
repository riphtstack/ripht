<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * A snapshot of one context's subtree, read through {@see Context::diagnostics}: the context
 * and every context derived from it. For tests and diagnostics, not a metrics API.
 */
final readonly class Diagnostics
{
    /**
     * @param int $liveBindings fiber-local records held by fibers whose body has not ended and
     *        whose bound context lies in the subtree, counted at read time; the root counts
     *        every live record in the run
     * @param int $wakes how many times a fiber bound in the subtree resumed from a park (timer,
     *        I/O, channel, join, cancel, deadline, hold); a fiber's start is not a wake
     */
    public function __construct(
        public int $liveBindings,
        public int $wakes,
    ) {}
}
