<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * The scheduler idle notification a {@see Runtime} installs: `$callback` runs once per
 * idle period that lasts at least `$afterNs` nanoseconds. A period starts when the loop
 * first waits after fibers ran and ends when the next fiber steps. The callback runs on
 * the loop, outside every fiber, and takes no arguments.
 */
final class Idle
{
    /** @param \Closure(): void $callback */
    private function __construct(
        private(set) int $afterNs,
        private(set) \Closure $callback,
    ) {}

    /**
     * Run `$callback` once per idle period of at least `$seconds`.
     *
     * @param \Closure(): void $callback
     *
     * @throws IdleRefused when `$seconds` is not a positive, finite duration of at least
     *         one nanosecond
     */
    public static function after(float $seconds, \Closure $callback): self
    {
        $ns = $seconds * 1_000_000_000;
        if (!($ns >= 1.0 && $ns < (float) PHP_INT_MAX)) {
            throw IdleRefused::threshold($seconds);
        }

        return new self((int) $ns, $callback);
    }
}
