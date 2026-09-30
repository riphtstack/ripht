<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Contract\Completion;
use Ripht\Contract\Context as ContextContract;
use Ripht\Contract\Runnable;
use Ripht\Outcome\Refused;

/**
 * The shared produce-core of a logical fork crossing: build the `Boot` from the carried
 * config slice, load the app's boot file through {@see BootFile} (once per process),
 * rehydrate the crossed overrides and the `Runnable` through the app's `Registry`
 * (operation-fingerprint- and allowlist-gated), build the far env with the app's env
 * closure, and run the unit under a scope carrying it — returning the settled
 * `Completion`, or a `Refused` for any gate it fails.
 *
 * ONE unit, TWO call sites, so the crossing is genuinely the same however it runs:
 *   - {@see ForkChild::produce} — the spawned sibling, which reads the init frame off
 *     the inherited socket, calls this on a fresh root, and encodes the result to a
 *     reply frame.
 *   - {@see Context::runProcess} in deterministic mode — the in-process path, which
 *     round-trips the same init through the fork body codec in memory and calls this on
 *     the CURRENT context as a coroutine (no OS spawn, no fresh Runtime).
 *
 * It receives the DECODED init array and the host context to run under, and never
 * touches a socket, a pid, or the fork transport — that stays with the caller, which is
 * what lets the identical crossing run spawned or in-process.
 *
 * @phpstan-import-type Init from ProcessCodec
 */
final class ForkCore
{
    /**
     * Re-exported for the fork transport: {@see ForkChild} reads the inherited socket
     * handle from this env var. The fork-reserved vars are OWNED by {@see FactsBuilder}
     * (which strips them from `Boot::$envVars`); re-exporting the handle here keeps
     * `ForkChild`'s reference resolving through a one-way ForkCore→FactsBuilder
     * dependency, with no cycle back into the builder.
     */
    public const string HANDLE_ENV = FactsBuilder::HANDLE_ENV;

    /**
     * Rebuild the far world from a decoded init array and run its `Runnable` under a
     * scope carrying the app's env. Every failure knowable here — protocol skew, a boot
     * file that is missing, returns no `App`, throws, or loads itself, an unauthenticated
     * or undeclared class — returns a `Refused` VALUE; a returning unit returns its
     * `Completion`.
     *
     * `secret_keys` rides beside `config_snapshot` as egress/redaction metadata; it has no
     * reader here and is not part of the `Boot`.
     *
     * @param Init $init
     */
    public static function produce(array $init, ContextContract $host): Completion|Refused
    {
        if (($init['protocol'] ?? 0) !== ProcessCodec::PROTOCOL) {
            return new Refused('', 'init_protocol_mismatch');
        }

        $boot = FactsBuilder::build($init['config_snapshot'] ?? []);
        $app = BootFile::load($init['boot_path'] ?? '', $boot);
        if ($app instanceof Refused) {
            return $app;
        }

        $crossed = [];
        foreach ($init['crossed_wire'] ?? [] as $wire) {
            $rebuilt = $app->registry->rehydrate($wire);
            if ($rebuilt instanceof Refused) {
                return $rebuilt;
            }
            $crossed[] = $rebuilt;
        }

        $farEnv = ($app->env)($boot, $crossed === [] ? null : $crossed);

        $runnableWire = $init['runnable_wire'] ?? [];
        $rebuilt = $app->registry->rehydrate($runnableWire);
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
}
