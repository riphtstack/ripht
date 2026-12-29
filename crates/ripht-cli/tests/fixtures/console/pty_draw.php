<?php

declare(strict_types=1);

/**
 * Runs on a real terminal: opens the console in alternate-screen mode, waits for the handler's ready
 * frame, renders one known message, and closes the duplex so the handler restores the terminal. Then a
 * `ripht_process_run` child — stdin `/dev/null`, stdout the same terminal — tries the console too. Prints
 * one `RESULT:` line of JSON once the parent's session has ended, including the terminal's modes as
 * `stty -a` reports them then.
 */
require __DIR__ . '/frames.php';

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

$config = json_decode((string) file_get_contents(__DIR__ . '/session-config.json'), true, flags: JSON_THROW_ON_ERROR);
$config['mode'] = 'alt';

$open = ripht_duplex_open('console');
$ready = null;
$during = null;
if (($open['ok'] ?? false) === true) {
    $handle = $open['handle'];
    writeFrame($handle, json_encode($config, JSON_THROW_ON_ERROR));
    $ready = readFrame($handle);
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
    $reply = readFrame($run['handle']);
    pcntl_waitpid($run['pid'], $status);
    $child = $reply === null ? null : json_decode($reply, true, flags: JSON_THROW_ON_ERROR);
}

// Terminal modes as the shell sees them once the session finishes.
$modes = (string) shell_exec('stty -a 2>&1');

echo 'RESULT:' . json_encode(['open' => $open, 'ready' => $ready, 'child' => $child, 'modes' => $modes, 'during' => $during], JSON_THROW_ON_ERROR) . "\n";
