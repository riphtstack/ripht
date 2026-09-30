<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Runtime\Redact;
use Ripht\Runtime\WireData;

/**
 * One app a Runtime can boot: its boot file, resolved to a real path when the entry is
 * built, plus the config slice and secret keys that belong to that app alone. A crossing
 * into the app carries this slice and nothing from any other app.
 *
 * A dump (`var_dump`, `print_r`) shows the config's keys and masks every value; the
 * properties still read the real config.
 */
final readonly class AppEntry
{
    public string $path;

    /**
     * @param array<string, mixed> $config the app's resolved config slice, handed to its
     *        env as `Boot::$config`; every crossing into the app carries it, so it must be
     *        wire-safe data ({@see WireData::isSafe})
     * @param list<string> $secretKeys the top-level config keys whose values are secret,
     *        for redaction at egress; never part of the `Boot`
     *
     * @throws BootRefused when the boot file does not exist, or the config is not wire-safe data
     */
    public function __construct(
        string $path,
        #[\SensitiveParameter]
        public array $config = [],
        #[\SensitiveParameter]
        public array $secretKeys = [],
    ) {
        $real = realpath($path);
        if ($real === false || !is_file($real)) {
            throw BootRefused::missing($path);
        }
        if (!WireData::isSafe($config)) {
            throw BootRefused::configNotData($real);
        }
        $this->path = $real;
    }

    /** @return array{path: string, config: array<array-key, mixed>, secretKeys: list<string>} */
    public function __debugInfo(): array
    {
        return [
            'path' => $this->path,
            'config' => Redact::shape($this->config),
            'secretKeys' => $this->secretKeys,
        ];
    }
}
