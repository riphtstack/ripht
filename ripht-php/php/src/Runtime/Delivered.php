<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * The resume payload the scheduler hands a fiber parked in a channel when a value
 * (or a send-acknowledgement) is delivered to it. A distinct marker — not a bare
 * scalar — so `receive`/`send` tell "a value arrived" from `Closed` and from a
 * `CancelSignal` without a "is null a value or a sentinel?" ambiguity.
 */
final readonly class Delivered
{
    public function __construct(
        public mixed $value = null,
    ) {}
}
