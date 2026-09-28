<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * The IDENTITY tier of a fork's host facts — everything that DIFFERS between the
 * parent and a spawned child. It is held by the fork machinery and is NEVER passed
 * to a `Comproot` (that separation is the deterministic-reconstruction guarantee;
 * see `ReproducingFacts`). The transport fd, the child-mode marker, and the
 * projected wire are lower-level bootstrap inputs consumed by the host, not
 * surfaced here — this struct carries only the identity a far unit may legitimately
 * read for tracing/correlation.
 */
final readonly class IdentityFacts
{
    public function __construct(
        public int $pid,
        public int $parentPid,
        public string $correlationId,
        public ForkRole $role,
    ) {}
}
