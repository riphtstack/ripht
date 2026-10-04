<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\BootRefused;
use Ripht\Contract\Context as ContextContract;
use Ripht\Native\Forking;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Refused;

/**
 * The child-boot entry for Rust-owned forking, run by the re-exec'd sibling's
 * inline host boot, after its preamble's app autoloader. It reads the parent's version-led init frame off the inherited
 * socket, hands it to {@see ForkCore::produce} — the shared crossing core — encodes the
 * settled `Completion` (or `Refused`) back as a reply frame, then hard-exits before any
 * PHP shutdown so the fresh child leaves the parent's world untouched.
 *
 * The child declares the app it was booted from (and only that one), so a unit running here
 * can itself cross into a child: reading the init runs in one short runtime, and the crossing
 * runs in a second one that declares the app without booting it, so the app boots once, inside
 * the reply handling.
 *
 * This class owns ONLY the fork transport: the inherited socket, the reply framing, and
 * the hard exit. The logical crossing — loading the app's boot file, fingerprint- and
 * allowlist-gated rehydration, the far env, and the run — lives in
 * {@see ForkCore}, so the deterministic in-process path ({@see Context::runProcess}) runs
 * the byte-identical crossing without a spawn.
 *
 * @phpstan-import-type Init from ProcessCodec
 */
final class ForkChild
{
    /**
     * Boot the child: run the far unit, reply, and hard-exit. Returns an exit code
     * only on the paths that cannot reply (no handle) — the normal path ends the
     * process after flushing, never reaching a `return`.
     */
    public static function main(): int
    {
        $handleEnv = getenv(ForkCore::HANDLE_ENV);
        if ($handleEnv === false) {
            return 96;
        }
        $handle = (int) $handleEnv;

        $read = null;
        new Runtime()->run(static function () use ($handle, &$read): void {
            try {
                $read = self::init(Scheduler::current(), $handle);
            } catch (\Throwable $error) {
                $read = ProcessCodec::encodeCompletion(new HostFault('child_boot_failed: ' . $error->getMessage()));
            }
        });

        $cross = static function (ContextContract $root) use ($handle, $read): void {
            $scheduler = Scheduler::current();
            try {
                $body = is_array($read) ? self::produce($root, $read) : (string) $read;
            } catch (\Throwable $error) {
                $body = ProcessCodec::encodeCompletion(new HostFault('child_boot_failed: ' . $error->getMessage()));
            }
            Frame::write($scheduler, $handle, $body);
        };
        $apps = is_array($read) ? self::apps($read) : null;
        if ($apps === null) {
            new Runtime()->run($cross);
        } else {
            new Runtime()->runDeclaring($apps, $cross);
        }

        new Forking()->hardExit();
    }

    /**
     * The decoded init frame, or the reply body that ends the child when there is none.
     *
     * @return Init|string
     */
    private static function init(Scheduler $scheduler, int $handle): array|string
    {
        $initBody = Frame::read($scheduler, $handle);
        if ($initBody === null) {
            return ProcessCodec::encodeCompletion(new HostFault('init_frame_eof'));
        }

        try {
            $init = json_decode($initBody, true, 512, JSON_THROW_ON_ERROR);
        } catch (\JsonException) {
            return ProcessCodec::encodeRefused('', 'init_frame_corrupt');
        }

        if (!is_array($init)) {
            return ProcessCodec::encodeRefused('', 'init_frame_corrupt');
        }

        /** @var Init $init */
        return $init;
    }

    /**
     * The app this child was booted from, declared under the name its crossing used and as
     * `main`, so a unit running here can cross into a child of its own exactly as its parent
     * did. Null when the init does not name a loadable app; the child then runs bare and
     * {@see ForkCore::produce} answers for the init. Every field is checked before
     * {@see AppEntry} sees it, so building the declaration throws nothing but `BootRefused`.
     *
     * @param array<array-key, mixed> $init
     */
    private static function apps(array $init): ?Apps
    {
        $name = $init['app'] ?? Apps::MAIN;
        $path = $init['boot_path'] ?? null;
        $config = $init['config_snapshot'] ?? [];
        $secretKeys = $init['secret_keys'] ?? [];
        if (
            !is_string($name)
            || !is_string($path)
            || $path === ''
            || str_contains($path, "\0")
            || !is_array($config)
            || !is_array($secretKeys)
            || !array_is_list($secretKeys)
            || array_filter($secretKeys, is_string(...)) !== $secretKeys
        ) {
            return null;
        }

        /** @var array<string, mixed> $config */
        /** @var list<string> $secretKeys */
        try {
            $entry = new AppEntry($path, $config, $secretKeys);

            return Apps::bootedAs($name, $entry);
        } catch (BootRefused) {
            return null;
        }
    }

    /** @param Init $init */
    private static function produce(ContextContract $root, array $init): string
    {
        $result = ForkCore::produce($init, $root);

        return $result instanceof Refused
            ? ProcessCodec::encodeRefused($result->class, $result->reason)
            : ProcessCodec::encodeCompletion($result);
    }
}
