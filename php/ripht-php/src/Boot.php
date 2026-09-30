<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Runtime\Redact;

/**
 * The facts an app's env is built from: identical in the root and in a fresh child of
 * the same binary, by construction. A boot file's env closure receives one, so the env it
 * builds reproduces across processes. Process identity (pid, parent, the fork transport)
 * is not a field, so an env cannot branch on it.
 *
 * Every field but `config` is derived locally in each process, and reproduces only while
 * the process leaves it alone after boot: a `putenv()` or `chdir()` after boot makes a
 * child's facts differ from the root's. `config` is the app's own config slice, carried to
 * a child as data and never re-read from disk there.
 *
 * A dump (`var_dump`, `print_r`) shows every field as-is except `config`, whose keys stay
 * and whose values are masked.
 */
final readonly class Boot
{
    /**
     * @param array<string, string> $envVars the process environment, minus the variables
     *        the fork transport reserves
     * @param array<string, mixed> $config the app's config slice, resolved at the root
     */
    public function __construct(
        public string $buildFingerprint,
        public string $cwd,
        public array $envVars,
        #[\SensitiveParameter]
        public array $config,
        public string $os,
        public string $arch,
    ) {}

    /**
     * @return array{
     *     buildFingerprint: string,
     *     cwd: string,
     *     envVars: array<string, string>,
     *     config: array<array-key, mixed>,
     *     os: string,
     *     arch: string,
     * }
     */
    public function __debugInfo(): array
    {
        return [
            'buildFingerprint' => $this->buildFingerprint,
            'cwd' => $this->cwd,
            'envVars' => $this->envVars,
            'config' => Redact::shape($this->config),
            'os' => $this->os,
            'arch' => $this->arch,
        ];
    }
}
