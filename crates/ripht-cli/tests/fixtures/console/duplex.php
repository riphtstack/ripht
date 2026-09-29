<?php

declare(strict_types=1);

/**
 * Raw-floor helpers shared by the console endpoint fixtures: open the `"console"` duplex, send one
 * length-prefixed frame, and collect every frame the handler sends until it closes its end. Only the
 * `ripht_*` natives are used, so the fixtures need neither Composer nor the PHP runtime library.
 */

const CONSOLE_DEADLINE_S = 10.0;

/**
 * Opens the console, sends `$config`, and returns what came back.
 *
 * @return array{open: array<string, mixed>, frames: list<string>, eof: bool}
 */
function console_exchange(string $config): array
{
    $open = ripht_duplex_open('console');
    if (($open['ok'] ?? false) !== true) {
        return ['open' => $open, 'frames' => [], 'eof' => false];
    }

    $handle = $open['handle'];
    $frame = pack('N', strlen($config)) . $config;
    while ($frame !== '') {
        $written = ripht_fd_write($handle, $frame);
        if (($written['ok'] ?? false) !== true) {
            return ['open' => $open, 'frames' => [], 'eof' => false];
        }
        $frame = substr($frame, $written['written']);
    }

    ripht_fd_arm($handle, true, false);
    $buffer = '';
    $frames = [];
    $deadline = microtime(true) + CONSOLE_DEADLINE_S;

    while (microtime(true) < $deadline) {
        $read = ripht_fd_read($handle, 65536);
        if (($read['ok'] ?? false) === true && $read['data'] === '') {
            ripht_fd_close($handle);

            return ['open' => $open, 'frames' => $frames, 'eof' => true];
        }
        if (($read['ok'] ?? false) === true) {
            $buffer .= $read['data'];
            while (strlen($buffer) >= 4) {
                $length = unpack('N', substr($buffer, 0, 4))[1];
                if (strlen($buffer) < 4 + $length) {
                    break;
                }
                $frames[] = substr($buffer, 4, $length);
                $buffer = substr($buffer, 4 + $length);
            }
            continue;
        }
        // Nothing to read yet on the non-blocking handle: wait for readability.
        ripht_fd_poll(20_000_000);
    }

    return ['open' => $open, 'frames' => $frames, 'eof' => false];
}
