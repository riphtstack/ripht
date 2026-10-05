<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\App;
use Ripht\Boot;
use Ripht\Outcome\Refused;

/**
 * Loads a boot file at most once per process. The cache is keyed by real path, so two
 * spellings of one file share one evaluation, and it keeps the outcome whatever it was:
 * the `App`, or the refusal of a file that returned something else, threw, or loaded
 * itself. A file that failed is never evaluated again.
 *
 * The file runs in its own scope with one variable defined, `$boot`: the `Boot` of the
 * load that evaluates it. A boot file may read it (a wrapper reads the path of the app's
 * own boot file from `$boot->config`) and may require other files; only the `App` it
 * returns is the contract. Because the file runs once, anything it reads from `$boot`
 * stays fixed for the rest of the process; config meant to vary belongs in `App::$env`.
 *
 * Refusals: `boot_missing` · `boot_invalid` · `boot_failed` · `boot_reentered`, each with
 * class `''`. The cache grows by one entry per distinct boot file and is never evicted:
 * eviction would evaluate a file a second time.
 */
final class BootFile
{
    // These four are static because they mirror PHP's process-wide class table: a second
    // evaluation of a boot file would redeclare its classes, so the engine leaves no other owner.

    /** @var array<string, App|Refused> real path => the outcome of its one evaluation */
    private static array $loaded = [];

    /** @var array<string, string> real path => the failure of a file that threw */
    private static array $faults = [];

    /** @var array<string, bool> real path => whether the file loaded itself while evaluating */
    private static array $evaluating = [];

    /** The path the next evaluation requires, read before the file runs. */
    private static string $next = '';

    public static function load(string $path, Boot $boot): App|Refused
    {
        $real = realpath($path);
        if ($real === false || !is_file($real)) {
            return new Refused('', 'boot_missing');
        }
        if (array_key_exists($real, self::$loaded)) {
            return self::$loaded[$real];
        }
        if (array_key_exists($real, self::$evaluating)) {
            self::$evaluating[$real] = true;

            return new Refused('', 'boot_reentered');
        }

        self::$evaluating[$real] = false;
        try {
            $returned = self::evaluate($real, $boot);
            $outcome = $returned instanceof App ? $returned : new Refused('', 'boot_invalid');
        } catch (\Throwable $error) {
            self::$faults[$real] = $error::class . ': ' . $error->getMessage();
            $outcome = new Refused('', 'boot_failed');
        }
        if (self::reentered($real)) {
            $outcome = new Refused('', 'boot_reentered');
        }
        unset(self::$evaluating[$real]);

        return self::$loaded[$real] = $outcome;
    }

    /** The recorded failure of a boot file that threw, or null. */
    public static function fault(string $path): ?string
    {
        $real = realpath($path);

        return $real === false ? null : self::$faults[$real] ?? null;
    }

    /** Whether the file at `$real` loaded itself while it was being evaluated. */
    private static function reentered(string $real): bool
    {
        return self::$evaluating[$real] ?? false;
    }

    private static function evaluate(string $real, Boot $boot): mixed
    {
        /** The path is read from {@see $next}, so `$boot` is the only variable the file sees. */
        self::$next = $real;

        return (static function (Boot $boot): mixed {
            return require self::$next;
        })($boot);
    }
}
