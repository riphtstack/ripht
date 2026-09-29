<?php

declare(strict_types=1);

/**
 * Length-delimited frames (`[u32 BE length][body]`) over a floor handle, through the
 * raw `ripht_fd_*` natives, so the fixtures need no Composer install.
 */

const FRAME_TIMEOUT_NS = 5_000_000_000;

function frame_write(int $handle, string $body): void
{
    $data = pack('N', strlen($body)) . $body;

    while ($data !== '') {
        $wrote = ripht_fd_write($handle, $data);

        if (($wrote['ok'] ?? false) !== true) {
            throw new RuntimeException('write refused: ' . json_encode($wrote));
        }

        $data = substr($data, $wrote['written']);
    }
}

/**
 * The next frame's body, or null once the far side closes. `$buffer` carries bytes
 * past the frame into the next call.
 */
function frame_read(int $handle, string &$buffer): ?string
{
    $deadline = hrtime(true) + FRAME_TIMEOUT_NS;
    $armed = ripht_fd_arm($handle, true, false);

    if (($armed['ok'] ?? false) !== true) {
        throw new RuntimeException('arm refused: ' . json_encode($armed));
    }

    while (true) {
        if (strlen($buffer) >= 4) {
            $length = unpack('N', $buffer)[1];

            if (strlen($buffer) >= 4 + $length) {
                $body = substr($buffer, 4, $length);
                $buffer = substr($buffer, 4 + $length);

                return $body;
            }
        }

        $left = $deadline - hrtime(true);

        if ($left <= 0) {
            throw new RuntimeException('timed out waiting for a frame');
        }

        $polled = ripht_fd_poll($left);

        if (($polled['ok'] ?? false) !== true) {
            throw new RuntimeException('poll refused: ' . json_encode($polled));
        }

        if ($polled['events'] === []) {
            continue;
        }

        $read = ripht_fd_read($handle, 65536);

        if (($read['ok'] ?? false) !== true) {
            throw new RuntimeException('read refused: ' . json_encode($read));
        }

        if ($read['data'] === '') {
            return null;
        }

        $buffer .= $read['data'];
    }
}
