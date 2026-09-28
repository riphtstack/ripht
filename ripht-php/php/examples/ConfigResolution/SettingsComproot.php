<?php

declare(strict_types=1);

namespace Ripht\Examples\ConfigResolution;

use Ripht\Contract\Comproot;
use Ripht\Fork\ReproducingFacts;

/**
 * The example app's composition root: a PURE function of `(ReproducingFacts, crossed)`
 * that types the already-resolved config snapshot into an `AppSettings`. The resolver
 * that produced the snapshot ran host-side, at the call site, BEFORE the Runtime booted
 * — the comproot only consumes the snapshot as data, never re-reading a file, an env var,
 * or a clock, so the same facts always yield the same base Env.
 */
final class SettingsComproot implements Comproot
{
    public function __invoke(ReproducingFacts $facts, mixed $crossed = null): mixed
    {
        $config = $facts->config;

        return new AppSettings(
            appName: self::string($config, 'app_name', 'unknown'),
            dbDsn: self::string($config, 'db_dsn', ''),
            dbPassword: self::string($config, 'db_password', ''),
            logLevel: self::string($config, 'log_level', 'info'),
            cacheTtl: self::int($config, 'cache_ttl', 0),
        );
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
