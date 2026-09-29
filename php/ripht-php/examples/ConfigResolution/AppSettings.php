<?php

declare(strict_types=1);

namespace Ripht\Examples\ConfigResolution;

use Ripht\Contract\Context;

/**
 * The consumer-owned, typed environment the comproot builds from the resolved config
 * snapshot. It is opaque `mixed` to core; here it is a concrete value object. `of()`
 * binds it from the scope's carried value at the dispatch boundary — the sanctioned
 * unwrap production consumers use — and fails loudly when no comproot established one.
 */
final readonly class AppSettings
{
    public function __construct(
        public string $appName,
        public string $dbDsn,
        public string $dbPassword,
        public string $logLevel,
        public int $cacheTtl,
    ) {}

    public static function of(Context $context): self
    {
        $carried = $context->carried();

        return $carried instanceof self
            ? $carried
            : throw new \LogicException('the AppSettings was not established on this scope');
    }
}
