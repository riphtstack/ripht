<?php

declare(strict_types=1);

namespace Ripht;

/**
 * One app a Runtime can boot: its boot file, resolved to a real path when the entry is
 * built, plus the config slice and secret keys that belong to that app alone. A crossing
 * into the app carries this slice and nothing from any other app.
 */
final readonly class AppEntry
{
    public string $path;

    /**
     * @param array<string, mixed> $config the app's resolved config slice, handed to its
     *        env as `Boot::$config`
     * @param list<string> $secretKeys the top-level config keys whose values are secret,
     *        for redaction at egress; never part of the `Boot`
     *
     * @throws BootRefused when the boot file does not exist
     */
    public function __construct(
        string $path,
        public array $config = [],
        public array $secretKeys = [],
    ) {
        $real = realpath($path);
        if ($real === false || !is_file($real)) {
            throw BootRefused::missing($path);
        }
        $this->path = $real;
    }
}
