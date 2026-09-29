<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * A stand-in for the runtime library's fork-child entry, installed as a test
 * application's `vendor/autoload.php`, so `ripht run`'s fork is tested without
 * Composer or that library. It reads one length-prefixed init frame from the
 * inherited handle and replies with one JSON frame describing what the child saw.
 */
final class ForkChild
{
    public static function main(): int
    {
        $handle = getenv('RIPHT_FORK_CHILD_HANDLE');

        if ($handle === false) {
            return 96;
        }

        $handle = (int) $handle;
        $init = self::readFrame($handle);

        if ($init === null) {
            return 95;
        }

        /** @var array{body: string, fp: string} $wire */
        $wire = json_decode($init, true, 8, JSON_THROW_ON_ERROR);
        $reply = json_encode([
            'secret_env_absent' => getenv('RIPHT_FP_SECRET') === false,
            'marker_absent' => getenv('RIPHT_FORK_CHILD') === false,
            'fd_absent' => getenv('RIPHT_FORK_CHILD_FD') === false,
            'verify' => ripht_fingerprint_verify($wire['body'], $wire['fp']),
        ], JSON_THROW_ON_ERROR);

        return self::writeFrame($handle, $reply) ? 0 : 94;
    }

    private static function readFrame(int $handle): ?string
    {
        $prefix = self::readExact($handle, 4);

        if ($prefix === null) {
            return null;
        }

        /** @var array{1: int} $length */
        $length = unpack('N', $prefix);

        return self::readExact($handle, $length[1]);
    }

    private static function readExact(int $handle, int $length): ?string
    {
        $buffer = '';

        while (strlen($buffer) < $length) {
            $read = ripht_fd_read($handle, $length - strlen($buffer));

            if (($read['ok'] ?? false) !== true || $read['data'] === '') {
                return null;
            }

            $buffer .= $read['data'];
        }

        return $buffer;
    }

    private static function writeFrame(int $handle, string $body): bool
    {
        $frame = pack('N', strlen($body)) . $body;

        while ($frame !== '') {
            $written = ripht_fd_write($handle, $frame);

            if (($written['ok'] ?? false) !== true) {
                return false;
            }

            $frame = substr($frame, $written['written']);
        }

        return true;
    }
}
