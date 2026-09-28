<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Contract\Completion;
use Ripht\Contract\Comproot;
use Ripht\Contract\Context as ContextContract;
use Ripht\Contract\RegistryProvider;
use Ripht\Contract\Runnable;
use Ripht\Fork\ReproducingFacts;
use Ripht\Outcome\Refused;
use Ripht\Registry;

/**
 * The shared produce-core of a logical fork crossing: resolve the app `Comproot` by
 * class-string, rebuild its `Registry` (the allowlist), rehydrate the crossed overrides
 * and the `Runnable` through it (operation-fingerprint- and allowlist-gated), build the
 * far `Env`, and run the unit under a scope carrying that `Env` — returning the settled
 * `Completion`, or a `Refused` for any gate it fails.
 *
 * ONE unit, TWO call sites, so the crossing is genuinely the same however it runs:
 *   - {@see ForkChild::produce} — the spawned sibling, which reads the init frame off
 *     the inherited socket, calls this on a fresh root, and encodes the result to a
 *     reply frame.
 *   - {@see Context::runProcess} in deterministic mode — the in-process path, which
 *     round-trips the same init through the v7 codec in memory and calls this on the
 *     CURRENT context as a coroutine (no OS spawn, no fresh Runtime).
 *
 * It receives the DECODED init array and the host context to run under, and never
 * touches a socket, a pid, or the fork transport — that stays with the caller, which is
 * what lets the identical crossing run spawned or in-process.
 */
final class ForkCore
{
    /** The fork-reserved env vars, stripped from `ReproducingFacts::$env` so a comproot never sees them. */
    public const string MARKER_ENV = 'RIPHT_FORK_CHILD';

    public const string FD_ENV = 'RIPHT_FORK_CHILD_FD';

    public const string HANDLE_ENV = 'RIPHT_FORK_CHILD_HANDLE';

    /**
     * Rebuild the far world from a decoded init array and run its `Runnable` under a
     * scope carrying the comproot-built `Env`. Every failure knowable here — protocol
     * skew, a missing autoload, a missing/wrong comproot, an unauthenticated or unlisted
     * class — returns a `Refused` VALUE; a returning unit returns its `Completion`. The
     * autoload require is idempotent, so it is a no-op on the in-process path where the
     * app is already loaded.
     *
     * @param array{protocol?: int, autoload_path?: string, comproot_class?: string, config_snapshot?: array<string, mixed>, runnable_wire?: array{v?: int, class?: string, args?: array<string, mixed>, id?: string, caps?: list<string>, fp?: string}, crossed_wire?: list<array{v?: int, class?: string, args?: array<string, mixed>, id?: string, caps?: list<string>, fp?: string}>} $init
     */
    public static function produce(array $init, ContextContract $host): Completion|Refused
    {
        if (($init['protocol'] ?? 0) !== ProcessCodec::PROTOCOL) {
            return new Refused('', 'init_protocol_mismatch');
        }

        $autoloadPath = $init['autoload_path'] ?? '';
        if ($autoloadPath === '' || !is_file($autoloadPath)) {
            return new Refused('', 'autoload_missing');
        }
        require_once $autoloadPath;

        $comprootClass = $init['comproot_class'] ?? '';
        if (!class_exists($comprootClass)) {
            return new Refused($comprootClass, 'comproot_missing');
        }
        $comproot = new $comprootClass();
        if (!$comproot instanceof Comproot) {
            return new Refused($comprootClass, 'not_comproot');
        }

        /** The allowlist lives in the Registry the comproot rebuilds; a comproot without one refuses everything. */
        $registry = $comproot instanceof RegistryProvider ? $comproot->registry() : new Registry();

        $crossed = [];
        foreach ($init['crossed_wire'] ?? [] as $wire) {
            $rebuilt = $registry->rehydrate($wire);
            if ($rebuilt instanceof Refused) {
                return $rebuilt;
            }
            $crossed[] = $rebuilt;
        }

        $farEnv = $comproot(self::facts($init, $autoloadPath), $crossed === [] ? null : $crossed);

        $runnableWire = $init['runnable_wire'] ?? [];
        $rebuilt = $registry->rehydrate($runnableWire);
        if (!$rebuilt instanceof Runnable) {
            if ($rebuilt instanceof Refused) {
                return $rebuilt;
            }

            return new Refused($runnableWire['class'] ?? '', 'not_runnable');
        }

        $scope = $host->withCarried($farEnv);

        return $scope->parallel(
            [static fn (ContextContract $inner): mixed => $rebuilt($inner)],
        )[0];
    }

    /**
     * Assemble `ReproducingFacts`: the reproducing fields derived LOCALLY (identical by
     * construction in a fresh child of the same binary, and equally the live values on
     * the in-process path), plus the config snapshot the parent captured and passed —
     * the one field that crosses as data because it is disk-read and not covered by the
     * seal-after-boot immutability.
     *
     * @param array{config_snapshot?: array<string, mixed>} $init
     */
    private static function facts(array $init, string $autoloadPath): ReproducingFacts
    {
        return new ReproducingFacts(
            buildFingerprint: self::buildFingerprint(),
            cwd: getcwd() ?: '',
            env: self::localEnv(),
            config: $init['config_snapshot'] ?? [],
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
     * comproot cannot read them even here. On the in-process path they are simply absent,
     * so the strip is a harmless no-op.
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
