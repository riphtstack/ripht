<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;

/**
 * The consumer-owned far environment: opaque `mixed` to core, typed here. `of()` binds
 * it from the far scope's carried value at the dispatch boundary; a scope that carries
 * none raises the consumer error, never the engine's.
 */
final readonly class AppEnv
{
    public function __construct(
        public Doubler $doubler,
        public Multiplier $multiplier,
        public ?Note $note = null,
    ) {}

    public static function of(Context $context): self
    {
        $carried = $context->carried();

        return $carried instanceof self
            ? $carried
            : throw MissingEnv::notEstablished();
    }
}
