<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Fork\ReproducingFacts;

/**
 * The ONE builder of a fork's REPRODUCING facts, called with the SAME-source inputs at
 * root boot ({@see Runtime::run}) and at a fork crossing ({@see ForkCore::produce}). That
 * single call site is the determinism enforcer: identical `(configSnapshot, autoloadPath)`
 * in a fresh child of the same binary yields a byte-identical `ReproducingFacts` by
 * construction, which is exactly what lets a fork re-run reproduce the parent's base `Env`.
 *
 * Every field but `config` is derived LOCALLY and is reproducing only under the #8
 * seal-after-boot immutability (no post-boot `putenv`/`chdir`); `config` is the one field
 * that crosses as data because it is disk-read and outside that immutability.
 *
 * The fork-reserved transport vars are OWNED here — they are stripped from `envVars` so a
 * comproot never sees them even on the fork path. {@see ForkCore} re-exports `HANDLE_ENV`
 * for the fork transport, a one-way ForkCore→FactsBuilder dependency that keeps the builder
 * and the crossing core acyclic.
 */
final class FactsBuilder
{
    /** The fork-reserved env vars, stripped from `ReproducingFacts::$envVars` so a comproot never sees them. */
    public const string MARKER_ENV = 'RIPHT_FORK_CHILD';

    public const string FD_ENV = 'RIPHT_FORK_CHILD_FD';

    public const string HANDLE_ENV = 'RIPHT_FORK_CHILD_HANDLE';

    /**
     * Build the reproducing facts from the two SAME-source inputs both call sites pass:
     * the host-materialized config snapshot (crossed as data) and the app autoload path
     * (whose directory is the app root). Everything else — the runtime/build fingerprint,
     * cwd, the fork-reserved-stripped env, os, and arch — is derived locally and is
     * identical in a fresh child of the same binary.
     *
     * @param array<string, mixed> $configSnapshot
     */
    public static function build(array $configSnapshot, string $autoloadPath): ReproducingFacts
    {
        return new ReproducingFacts(
            buildFingerprint: self::buildFingerprint(),
            cwd: getcwd() ?: '',
            envVars: self::localEnv(),
            config: $configSnapshot,
            appRoot: dirname($autoloadPath),
            os: PHP_OS_FAMILY,
            arch: php_uname('m'),
        );
    }

    /** The runtime/build identity — the static prefix plus the loaded extension set. */
    private static function buildFingerprint(): string
    {
        $extensions = get_loaded_extensions();
        sort($extensions);

        return hash('xxh128', PHP_VERSION . '|' . implode(',', $extensions));
    }

    /**
     * The application environment with the fork-reserved transport vars removed, so a
     * comproot cannot read them even here. At root and on the in-process path they are
     * simply absent, so the strip is a harmless no-op.
     *
     * @return array<string, string>
     */
    private static function localEnv(): array
    {
        $env = getenv();
        unset($env[self::MARKER_ENV], $env[self::FD_ENV], $env[self::HANDLE_ENV]);

        return $env;
    }
}
