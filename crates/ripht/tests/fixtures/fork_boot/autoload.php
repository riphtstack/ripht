<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * A stand-in for the runtime library's fork-child entry, so the floor's fork is
 * tested without that library. It reads one length-prefixed init frame from the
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

        /** @var array{body: string, fp: string, needle: string} $wire */
        $wire = json_decode($init, true, 8, JSON_THROW_ON_ERROR);
        $reply = json_encode([
            'init' => base64_encode($init),
            'marker_absent' => getenv('RIPHT_FORK_CHILD') === false,
            'fd_absent' => getenv('RIPHT_FORK_CHILD_FD') === false,
            'secret_env_absent' => getenv('RIPHT_FP_SECRET') === false,
            'needle_in_environ' => self::environContains($wire['needle']),
            'stdin_is_dev_null' => self::stdinIsDevNull(),
            'verify' => ripht_fingerprint_verify($wire['body'], $wire['fp']),
            'mint' => ripht_fingerprint_mint($wire['body']),
        ], JSON_THROW_ON_ERROR);

        return self::writeFrame($handle, $reply) ? 0 : 94;
    }

    private static function environContains(string $needle): bool
    {
        if ($needle === '') {
            return false;
        }

        foreach (getenv() as $name => $value) {
            if (str_contains((string) $name, $needle) || str_contains($value, $needle)) {
                return true;
            }
        }

        return false;
    }

    private static function stdinIsDevNull(): bool
    {
        $stdin = fstat(STDIN);
        $null = stat('/dev/null');

        return $stdin !== false
            && $null !== false
            && $stdin['dev'] === $null['dev']
            && $stdin['ino'] === $null['ino'];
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
