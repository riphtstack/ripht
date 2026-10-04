<?php

declare(strict_types=1);

namespace Ripht\Tests\Runner;

/**
 * One script the runner executes in its own host process, and how its result is judged.
 *
 * `script` is relative to the package root. `env` is added to the runner's own
 * environment for this stage only, which is how the real host gets per-stage values:
 * `ripht run` takes no `KEY=VALUE` arguments, and PHP's `getenv()` reads the process
 * environment.
 */
class Stage
{
    /**
     * @param list<string> $args
     * @param array<string, string> $env
     */
    private function __construct(
        private(set) string $script,
        private(set) Host $host,
        private(set) Check $check,
        private(set) array $args,
        private(set) array $env,
        private(set) string $marker,
        private(set) ?int $timeoutSeconds = null,
    ) {}

    /**
     * A stage script that prints a JSON report and exits 0 only when every case held.
     * `timeoutSeconds` replaces the runner's default for a stage whose broken form hangs, so it
     * fails fast.
     *
     * @param list<string> $args
     * @param array<string, string> $env
     */
    public static function report(
        string $script,
        Host $host = Host::Ripht,
        array $args = [],
        array $env = [],
        ?int $timeoutSeconds = null,
    ): self {
        return new self(
            script: $script,
            host: $host,
            check: Check::Report,
            args: $args,
            env: $env,
            marker: '',
            timeoutSeconds: $timeoutSeconds,
        );
    }

    /**
     * The std-streaming stage: stdin is fed and closed, stderr is left unread long enough
     * for a 256 KiB write to park on a full pipe, and the payload is compared byte-exact.
     */
    public static function stdStreaming(string $script): self
    {
        return new self(
            script: $script,
            host: Host::Ripht,
            check: Check::StdStreaming,
            args: [],
            env: [],
            marker: '',
        );
    }

    /** An example app: it exits 0 and its stdout contains `marker`. */
    public static function example(
        string $script,
        string $marker,
    ): self {
        return new self(
            script: $script,
            host: Host::Ripht,
            check: Check::Marker,
            args: [],
            env: [],
            marker: $marker,
        );
    }

    public function name(): string
    {
        return basename($this->script, '.php');
    }
}
