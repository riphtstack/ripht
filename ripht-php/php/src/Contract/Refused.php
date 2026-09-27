<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * The refusal VALUE from `Registry::rehydrate` — an undeclared class, a missing
 * class, a version skew, or an ungranted capability. Never a throw, never an
 * instantiation. "A tier refuses a command", as a value.
 */
final readonly class Refused
{
    public function __construct(
        public string $class,
        public string $reason,
    ) {}
}
