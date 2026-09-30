<?php

declare(strict_types=1);

namespace Ripht\Examples\ConfigResolution;

use Ripht\Contract\Context;

/**
 * The consumer-owned, typed environment the app's env builds from the resolved config
 * slice. It is opaque `mixed` to core; here it is a concrete value object. `of()` binds
 * it from the scope's carried value at the dispatch boundary — the sanctioned unwrap
 * production consumers use — and fails loudly when no app established one.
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

    /**
     * Type a resolved config slice, falling back per key when a value is absent or mistyped.
     *
     * @param array<string, mixed> $config
     */
    public static function fromConfig(array $config): self
    {
        return new self(
            appName: self::string($config, 'app_name', 'unknown'),
            dbDsn: self::string($config, 'db_dsn', ''),
            dbPassword: self::string($config, 'db_password', ''),
            logLevel: self::string($config, 'log_level', 'info'),
            cacheTtl: self::int($config, 'cache_ttl', 0),
        );
    }

    public static function of(Context $context): self
    {
        $carried = $context->carried();

        return $carried instanceof self
            ? $carried
            : throw new \LogicException('the AppSettings was not established on this scope');
    }

    /** @param array<string, mixed> $config */
    private static function string(array $config, string $key, string $fallback): string
    {
        $value = $config[$key] ?? null;

        return is_string($value) ? $value : $fallback;
    }

    /** @param array<string, mixed> $config */
    private static function int(array $config, string $key, int $fallback): int
    {
        $value = $config[$key] ?? null;

        return is_int($value) ? $value : $fallback;
    }
}
