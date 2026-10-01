<?php

declare(strict_types=1);

namespace Ripht\Runtime;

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
         * fresh child never runs engine teardown.
         */
        new Forking()->hardExit();
    }

    /**
     * Read + interpret the init frame and produce the reply body. A frame EOF is a
     * `HostFault` body and corrupt JSON a `Refused` body — both are knowable before there
     * is a decoded init; everything past the decode is {@see ForkCore::produce}'s, whose
     * `Completion|Refused` is encoded to the matching reply body here.
     */
    private static function produce(ContextContract $root, Scheduler $scheduler, int $handle): string
    {
        $initBody = Frame::read($scheduler, $handle);
        if ($initBody === null) {
            return ProcessCodec::encodeCompletion(new HostFault('init_frame_eof'));
        }

        try {
            /** @var Init $init */
            $init = json_decode($initBody, true, 512, JSON_THROW_ON_ERROR);
        } catch (\JsonException) {
            return ProcessCodec::encodeRefused('', 'init_frame_corrupt');
        }

        $result = ForkCore::produce($init, $root);

        return $result instanceof Refused
            ? ProcessCodec::encodeRefused($result->class, $result->reason)
            : ProcessCodec::encodeCompletion($result);
    }
}
