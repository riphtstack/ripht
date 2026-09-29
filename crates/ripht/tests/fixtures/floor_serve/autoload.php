<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * A stand-in for the runtime library's fork-child entry, spawned from a serve
 * worker. It reads one length-prefixed init frame, writes a line to its own
 * stdout (the worker's application stdout, never the response transport), and
 * replies with one JSON frame naming every inherited descriptor above 2 that is a
 * pipe: the worker's response transport is a pipe, so it appears here only when
 * it leaked across exec.
 */
final class ForkChild
{
    public const string ECHO_LINE = "floor-serve-child-echo\n";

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

        echo self::ECHO_LINE;
        flush();

        $reply = json_encode([
            'init' => $init,
            'inherited_pipes' => self::inheritedPipes(),
        ], JSON_THROW_ON_ERROR);

        return self::writeFrame($handle, $reply) ? 0 : 94;
    }

    /**
     * @return list<int>
     */
    private static function inheritedPipes(): array
    {
        $pipes = [];

        foreach (scandir('/dev/fd') ?: [] as $entry) {
            if (preg_match('/^\d+$/', $entry) !== 1 || (int) $entry <= 2) {
                continue;
            }

            $stat = @stat("/dev/fd/{$entry}");

            if ($stat !== false && ($stat['mode'] & 0170000) === 0010000) {
                $pipes[] = (int) $entry;
            }
        }

        return $pipes;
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
