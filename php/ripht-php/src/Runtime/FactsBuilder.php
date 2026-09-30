<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Boot;

/**
 * The one builder of a `Boot`, called with the same config slice at root boot
 * ({@see Runtime::run}) and at a crossing ({@see ForkCore::produce}). A fresh child of the
 * same binary given the same slice builds an identical `Boot`, which is what lets an app's
 * env reproduce across processes.
 *
 * Every field but `config` is derived locally, and reproduces only while the process does
 * not `putenv()` or `chdir()` after boot; `config` crosses as data.
 *
 * The fork transport's reserved variables are stripped from `envVars` here, so an env
 * never sees them. {@see ForkCore} re-exports `HANDLE_ENV` for the transport, which keeps
 * the dependency one-way, from the crossing core to this builder.
 */
final class FactsBuilder
{
    /** The fork-reserved env vars, stripped from `Boot::$envVars`. */
    public const string MARKER_ENV = 'RIPHT_FORK_CHILD';

    public const string FD_ENV = 'RIPHT_FORK_CHILD_FD';

    public const string HANDLE_ENV = 'RIPHT_FORK_CHILD_HANDLE';

    /**
     * Build the `Boot` for an app's config slice. The build fingerprint, cwd, environment,
     * os and arch are derived locally and are identical in a fresh child of the same binary.
     *
     * @param array<string, mixed> $config
     */
    public static function build(array $config): Boot
    {
        return new Boot(
            buildFingerprint: self::buildFingerprint(),
            cwd: getcwd() ?: '',
            envVars: self::localEnv(),
            config: $config,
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
     * The application environment with the fork-reserved transport vars removed. At root
     * and on the in-process path they are absent, so the strip is a no-op there.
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
