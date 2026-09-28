<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Contract\Comproot;
use Ripht\Contract\Context as ContextContract;
use Ripht\Contract\RegistryProvider;
use Ripht\Contract\Runnable;
use Ripht\Fork\ReproducingFacts;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Refused;
use Ripht\Registry;

/**
 * The child-boot entry for Rust-owned forking, run by the re-exec'd sibling's
 * `fork_child.php`. It reads the parent's version-led init frame off the inherited
 * socket, re-locates the app `Comproot` by class-string, rebuilds the base `Env` from
 * locally-derived `ReproducingFacts` plus the passed config snapshot, rehydrates the
 * `Runnable` through the comproot's `Registry` (gated), runs it under a scope carrying
 * that `Env`, and projects its `Completion` back — then hard-exits before any PHP
 * shutdown so the fresh child leaves the parent's world untouched.
 *
 * Nothing is inherited from a parent heap: the comproot is re-located, the reproducing
 * facts are derived here, and only the NAMED crossed overrides and the config snapshot
 * cross as projected data. That is the whole point of a fresh spawn over a fork.
 */
final class ForkChild
{
    /** The fork-reserved env vars, stripped from `ReproducingFacts::$env` so a comproot never sees them. */
    private const string MARKER_ENV = 'RIPHT_FORK_CHILD';

    private const string FD_ENV = 'RIPHT_FORK_CHILD_FD';

    private const string HANDLE_ENV = 'RIPHT_FORK_CHILD_HANDLE';

    /**
     * Boot the child: run the far unit, reply, and hard-exit. Returns an exit code
     * only on the paths that cannot reply (no handle) — the normal path SIGKILLs
     * after flushing, never reaching a `return`.
     */
    public static function main(): int
    {
        $handleEnv = getenv(self::HANDLE_ENV);
        if ($handleEnv === false) {
            return 96;
        }
        $handle = (int) $handleEnv;

        new Runtime()->run(static function (ContextContract $root) use ($handle): void {
            $scheduler = Scheduler::current();
            try {
                $body = self::produce($root, $scheduler, $handle);
            } catch (\Throwable $error) {
                $body = ProcessCodec::encodeCompletion(new HostFault('child_boot_failed: ' . $error->getMessage()));
            }
            Frame::write($scheduler, $handle, $body);
        });

        /**
         * The reply is flushed to the socket; hard-exit BEFORE any PHP shutdown so the
         * fresh child never runs engine teardown (mirrors the retired fork path).
         */
        posix_kill(posix_getpid() ?: 0, SIGKILL);

        return 0;
    }

    /**
     * Read + interpret the init frame and produce the reply body. Every failure that
     * is knowable here (protocol skew, a missing autoload, an unlisted class) returns
     * a refusal body; a returning unit returns a `Completion` body.
     */
    private static function produce(ContextContract $root, Scheduler $scheduler, int $handle): string
    {
        $initBody = Frame::read($scheduler, $handle);
        if ($initBody === null) {
            return ProcessCodec::encodeCompletion(new HostFault('init_frame_eof'));
        }

        try {
            /** @var array{protocol?: int, autoload_path?: string, comproot_class?: string, config_snapshot?: array<string, mixed>, runnable_wire?: array{v?: int, class?: string, args?: array<string, mixed>, id?: string, caps?: list<string>}, crossed_wire?: list<array{v?: int, class?: string, args?: array<string, mixed>, id?: string, caps?: list<string>}>} $init */
            $init = json_decode($initBody, true, 512, JSON_THROW_ON_ERROR);
        } catch (\JsonException) {
            return ProcessCodec::encodeRefused('', 'init_frame_corrupt');
        }

        if (($init['protocol'] ?? 0) !== ProcessCodec::PROTOCOL) {
            return ProcessCodec::encodeRefused('', 'init_protocol_mismatch');
        }

        $autoloadPath = $init['autoload_path'] ?? '';
        if ($autoloadPath === '' || !is_file($autoloadPath)) {
            return ProcessCodec::encodeRefused('', 'autoload_missing');
        }
        require_once $autoloadPath;

        $comprootClass = $init['comproot_class'] ?? '';
        if (!class_exists($comprootClass)) {
            return ProcessCodec::encodeRefused($comprootClass, 'comproot_missing');
        }
        $comproot = new $comprootClass();
        if (!$comproot instanceof Comproot) {
            return ProcessCodec::encodeRefused($comprootClass, 'not_comproot');
        }

        /** The allowlist lives in the Registry the comproot rebuilds; a comproot without one refuses everything. */
        $registry = $comproot instanceof RegistryProvider ? $comproot->registry() : new Registry();

        $crossed = [];
        foreach ($init['crossed_wire'] ?? [] as $wire) {
            $rebuilt = $registry->rehydrate($wire);
            if ($rebuilt instanceof Refused) {
                return ProcessCodec::encodeRefused($rebuilt->class, $rebuilt->reason);
            }
            $crossed[] = $rebuilt;
        }

        $farEnv = $comproot(self::facts($init, $autoloadPath), $crossed === [] ? null : $crossed);

        $runnableWire = $init['runnable_wire'] ?? [];
        $rebuilt = $registry->rehydrate($runnableWire);
        if (!$rebuilt instanceof Runnable) {
            if ($rebuilt instanceof Refused) {
                return ProcessCodec::encodeRefused($rebuilt->class, $rebuilt->reason);
            }

            return ProcessCodec::encodeRefused($runnableWire['class'] ?? '', 'not_runnable');
        }

        $scope = $root->withCarried($farEnv);
        $completion = $scope->parallel(
            [static fn (ContextContract $inner): mixed => $rebuilt($inner)],
        )[0];

        return ProcessCodec::encodeCompletion($completion);
    }

    /**
     * Assemble `ReproducingFacts`: the reproducing fields derived LOCALLY (identical by
     * construction in a fresh child of the same binary), plus the config snapshot the
     * parent captured and passed — the one field that crosses as data because it is
     * disk-read and not covered by the seal-after-boot immutability.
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
     * comproot cannot read them even here.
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
