<?php

declare(strict_types=1);

namespace Ripht\Tests\Runner;

/**
 * The binary a stage runs under, as copied into the package by `cargo xtask php-runtime`.
 *
 * `Ripht` is the real host (`ripht run <script>`): the native floor plus the console
 * endpoint, with an ephemeral fingerprint secret. `TestHost` is the floor plus the
 * test-only `echo` endpoint; it takes trailing arguments (`KEY=VALUE`, `--no-fp-secret`)
 * and is the only host that can start without a fingerprint secret.
 */
enum Host
{
    case Ripht;
    case TestHost;

    public function path(string $root): string
    {
        return match ($this) {
            self::Ripht => "{$root}/bin/ripht",
            self::TestHost => "{$root}/tests/bin/test-host",
        };
    }

    /**
     * @param list<string> $args
     * @return non-empty-list<string>
     */
    public function command(string $root, string $script, array $args): array
    {
        return match ($this) {
            self::Ripht => [$this->path($root), 'run', $script, ...$args],
            self::TestHost => [$this->path($root), $script, ...$args],
        };
    }
}
