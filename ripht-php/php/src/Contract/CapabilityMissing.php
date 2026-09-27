<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * Thrown by `Context::need()` when a required capability was never provided on
 * this context or an ancestor — a diagnosable configuration fault, surfaced at
 * the resolve site rather than as a downstream null-deref. (A misconfiguration,
 * not a unit outcome.)
 */
final class CapabilityMissing extends \RuntimeException
{
    public function __construct(
        public readonly string $capability,
    ) {
        parent::__construct("capability not provided to this context: {$capability}");
    }
}
