<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * CONFIG RESOLUTION — a plain PHP app on ripht-php, NOT Consumer and NOT a framework. It
 * is the generality proof for the config model: a CONSUMER-SIDE resolver (the closures
 * below) layers `defaults < files < per-env < envVars < secrets`, does `${VAR}`
 * interpolation, and key-sorts the result into a deterministic snapshot. That snapshot is
 * handed to the Runtime as `configSnapshot`, and the secret-tagged keys as `secretKeys`.
 * The comproot types the snapshot into an `AppSettings`, `$main` unwraps it via
 * `AppSettings::of($ctx)`, and `Ripht\Config\Redact` masks a secret before a log line.
 *
 * The resolver lives HERE, in the app, on purpose: config resolution is the deferred
 * `ripht-config` library's job (rule-of-3 — the machinery lands once a third consumer
 * needs it). This example is the reference pattern AND its first consumer, proving the
 * `configSnapshot` + `secretKeys` seam is framework-agnostic.
 *
 * Run (from the ripht-php crate root):
 *   ./target/debug/run_php php/examples/config_resolution.php
 *   composer -d php run example:config_resolution
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Config\Redact;
use Ripht\Contract\Context;
use Ripht\Examples\ConfigResolution\AppSettings;
use Ripht\Examples\ConfigResolution\SettingsComproot;
use Ripht\Runtime\Runtime;

/**
 * @return array<string, mixed>
 */
function config_resolution_demo(): array
{
    /**
     * The deterministic environment for this demo. A real app reads these from
     * `getenv()` at the call site; fixing them here keeps the example's output stable.
     */
    $env = [
        'APP_ENV' => 'production',
        'DB_HOST' => 'db.internal',
        'DB_PORT' => '5432',
        'LOG_LEVEL' => 'notice',
    ];

    /** The secret-sourced layer, separate from files/env and named in `secretKeys`. */
    $secrets = ['db_password' => 'p@ssw0rd-from-vault'];
    $secretKeys = ['db_password'];

    $snapshot = resolve_config(__DIR__ . '/config', $env['APP_ENV'], $env, $secrets);

    $runtime = new Runtime(
        comprootClass: SettingsComproot::class,
        configSnapshot: $snapshot,
        secretKeys: $secretKeys,
        autoloadPath: __DIR__ . '/../vendor/autoload.php',
    );

    /** @var array<string, mixed> $result */
    $result = $runtime->run(static function (Context $c) use ($snapshot, $secretKeys): array {
        $settings = AppSettings::of($c);

        /** Redact every secret-tagged key before the snapshot reaches a log line. */
        $safe = Redact::apply($snapshot, $secretKeys);
        $maskedPassword = is_string($safe['db_password'] ?? null) ? $safe['db_password'] : '';
        $logLine = sprintf(
            '[boot] app=%s db=%s password=%s',
            $settings->appName,
            $settings->dbDsn,
            $maskedPassword,
        );

        return [
            'app_name' => $settings->appName,
            'db_dsn' => $settings->dbDsn,
            'cache_ttl' => $settings->cacheTtl,
            'log_level' => $settings->logLevel,
            'redacted_snapshot' => $safe,
            'secret_masked' => ($safe['db_password'] ?? null) === Redact::MASK,
            'secret_absent_from_log' => !str_contains($logLine, $settings->dbPassword),
            'log_line' => $logLine,
        ];
    });

    return $result;
}

/**
 * The consumer-side resolver — the pattern the future `ripht-config` library will own.
 * Layers `defaults < files < per-env < envVars < secrets`, interpolates `${VAR}` from the
 * env map, then key-sorts into a deterministic snapshot. Resolution is by top-level key,
 * the same scope `Ripht\Config\Redact` masks by; nested-shape config is a future
 * refinement, out of scope for this reference.
 *
 * @param array<string, mixed> $env
 * @param array<string, mixed> $secrets
 * @return array<string, mixed>
 */
function resolve_config(string $configDir, string $appEnv, array $env, array $secrets): array
{
    $defaults = load_config_file($configDir . '/defaults.php');
    $files = load_config_file($configDir . '/app.php');
    $perEnvFile = $configDir . '/' . $appEnv . '.php';
    $perEnv = is_file($perEnvFile) ? load_config_file($perEnvFile) : [];

    /** The env-var overlay: only the keys the app chooses to map from the environment. */
    $fromEnv = [];
    if (isset($env['LOG_LEVEL']) && is_string($env['LOG_LEVEL'])) {
        $fromEnv['log_level'] = $env['LOG_LEVEL'];
    }

    $merged = [...$defaults, ...$files, ...$perEnv, ...$fromEnv, ...$secrets];

    $resolved = [];
    foreach ($merged as $key => $value) {
        $resolved[$key] = is_string($value) ? interpolate_value($value, $env) : $value;
    }
    ksort($resolved);

    return $resolved;
}

/**
 * Load one config layer file, which returns its associative array.
 *
 * @return array<string, mixed>
 */
function load_config_file(string $path): array
{
    /** @var array<string, mixed> $data */
    $data = require $path;

    return $data;
}

/**
 * Replace every `${VAR}` placeholder in a single string value from the env map, leaving
 * an unknown placeholder untouched.
 *
 * @param array<string, mixed> $vars
 */
function interpolate_value(string $value, array $vars): string
{
    foreach ($vars as $name => $replacement) {
        if (is_string($replacement)) {
            $value = str_replace('${' . $name . '}', $replacement, $value);
        }
    }

    return $value;
}

/** Auto-run only when executed directly (not when required by a test). */
if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(config_resolution_demo(), JSON_PRETTY_PRINT), "\n";
}
