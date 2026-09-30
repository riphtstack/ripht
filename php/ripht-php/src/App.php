<?php

declare(strict_types=1);

namespace Ripht;

/**
 * What a boot file returns. `registry` is the app's crossing allowlist: a unit or crossed
 * override rehydrates into this app only when the registry declares its class. `env` builds
 * the value a scope of this app carries, from a `Boot` and the crossed overrides (`null`
 * when nothing crossed), and must be a pure function of those two: it runs for the root
 * and for every crossing, and two processes given the same inputs must build the same env.
 */
final readonly class App
{
    /**
     * @param \Closure(Boot, ?list<object>): mixed $env
     */
    public function __construct(
        public Registry $registry,
        public \Closure $env,
    ) {}
}
