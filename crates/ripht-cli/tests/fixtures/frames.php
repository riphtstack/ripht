<?php

declare(strict_types=1);

/**
 * Reads and writes the length-prefixed frames of a duplex or a fork child's handle, through the
 * `ripht_*` natives only.
 */
function writeFrame(int $handle, string $body): bool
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

/**
 * The next whole frame, or null at the end of the stream or after 5 s. `$buffer` keeps the bytes that
 * arrived behind it.
 */
function readFrame(int $handle, string &$buffer = ''): ?string
{
    ripht_fd_arm($handle, true, false);
    $deadline = microtime(true) + 5.0;
    while (microtime(true) < $deadline) {
        if (strlen($buffer) >= 4) {
            $length = unpack('N', substr($buffer, 0, 4))[1];
            if (strlen($buffer) >= 4 + $length) {
                $body = substr($buffer, 4, $length);
                $buffer = substr($buffer, 4 + $length);

                return $body;
            }
        }
        $read = ripht_fd_read($handle, 65536);
        if (($read['ok'] ?? false) === true && $read['data'] === '') {
            return null;
        }
        if (($read['ok'] ?? false) === true) {
            $buffer .= $read['data'];
            continue;
        }
        ripht_fd_poll(20_000_000);
    }

    return null;
}
