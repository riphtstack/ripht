<?php

declare(strict_types=1);

/**
 * Runs on a real terminal: opens the console in alternate-screen mode, waits for the handler's ready
 * frame, renders one known message, and closes the duplex so the handler restores the terminal. Then a
 * `ripht_process_run` child — stdin `/dev/null`, stdout the same terminal — tries the console too. Prints
 * one `RESULT:` line of JSON once the parent's session has ended, including the terminal's modes as
 * `stty -a` reports them then.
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

/** The next whole frame from a non-blocking duplex handle, or null at EOF or after ~5 s. */
function nextFrame(int $handle, string &$buffer): ?string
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

/** What `stty -a` reports once the terminal takes whole lines, or no longer does, or after 5 s. */
function terminalModes(bool $wholeLines): string
{
    $deadline = microtime(true) + 5.0;
    do {
        $modes = (string) shell_exec('stty -a 2>&1');
        $isDone = str_contains($modes, '-icanon') !== $wholeLines;
        if (!$isDone) {
            usleep(10_000);
        }
    } while (!$isDone && microtime(true) < $deadline);

    return $modes;
}

$config = json_decode((string) file_get_contents(__DIR__ . '/session-config.json'), true);
$config['mode'] = 'alt';

$open = ripht_duplex_open('console');
$ready = null;
$during = null;
if (($open['ok'] ?? false) === true) {
    $handle = $open['handle'];
    $buffer = '';
    writeFrame($handle, json_encode($config, JSON_THROW_ON_ERROR));
    $ready = nextFrame($handle, $buffer);
    writeFrame($handle, json_encode([
        'v' => 3,
        'elements' => [['kind' => 'message', 'tone' => 'success', 'text' => 'PTY-PROOF', 'hint' => null]],
    ], JSON_THROW_ON_ERROR));
    $during = terminalModes(wholeLines: false);
    ripht_fd_close($handle);
    terminalModes(wholeLines: true);
}

$child = null;
$run = ripht_process_run();
if (($run['ok'] ?? false) === true) {
    writeFrame($run['handle'], 'go');
    $reply = '';
    while (true) {
        $read = ripht_fd_read($run['handle'], 65536);
        if (($read['ok'] ?? false) !== true || $read['data'] === '') {
            break;
        }
        $reply .= $read['data'];
    }
    pcntl_waitpid($run['pid'], $status);
    $child = strlen($reply) >= 4 ? json_decode(substr($reply, 4), true) : null;
}

// Terminal modes as the shell sees them once the session finishes.
$modes = (string) shell_exec('stty -a 2>&1');

echo 'RESULT:' . json_encode(['open' => $open, 'ready' => $ready, 'child' => $child, 'modes' => $modes, 'during' => $during], JSON_THROW_ON_ERROR) . "\n";
