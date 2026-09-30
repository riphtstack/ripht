<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Outcome\Refused;

/**
 * A boot the root cannot perform: a boot file that is missing, returns no `App`, throws,
 * or loads itself, an `AppEntry` config that is not wire-safe data, and an `Apps`
 * declaration that breaks its naming rules. `reason` is the same token a far-side
 * `Refused` carries for the boot-file cases.
 */
final class BootRefused extends \RuntimeException
{
    private function __construct(
        public readonly string $reason,
        public readonly string $path,
        string $message,
    ) {
        parent::__construct($message);
    }

    public static function missing(string $path): self
    {
        return new self('boot_missing', $path, "boot file not found: {$path}");
    }

    public static function invalid(string $path): self
    {
        return new self('boot_invalid', $path, "boot file did not return a Ripht\\App: {$path}");
    }

    public static function failed(string $path, string $detail): self
    {
        return new self('boot_failed', $path, "boot file threw: {$path}: {$detail}");
    }

    public static function reentered(string $path): self
    {
        return new self('boot_reentered', $path, "boot file loaded itself while it was evaluated: {$path}");
    }

    /** The message names the path only: a config value may be a secret and never enters it. */
    public static function configNotData(string $path): self
    {
        return new self('config_not_data', $path, "app config is not wire-safe data: {$path}");
    }

    public static function appNameInvalid(string $name): self
    {
        return new self(
            'app_name_invalid',
            '',
            "app name {$name} must be 1 to 64 bytes of [a-z0-9_-], starting with a lowercase letter",
        );
    }

    public static function appMainMissing(): self
    {
        return new self('app_main_missing', '', 'Apps must declare an app named main');
    }

    /** The root-side form of a boot file refusal, with the failure detail when one was recorded. */
    public static function from(Refused $refused, string $path, ?string $detail): self
    {
        return match ($refused->reason) {
            'boot_missing' => self::missing($path),
            'boot_failed' => self::failed($path, $detail ?? 'no detail recorded'),
            'boot_reentered' => self::reentered($path),
            default => self::invalid($path),
        };
    }
}
