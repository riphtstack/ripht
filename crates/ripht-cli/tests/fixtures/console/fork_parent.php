<?php

declare(strict_types=1);

/**
 * Forks one `ripht_process_run` child, whose stand-in `TestChild\Entry` (the application's
 * `vendor/autoload.php`) opens the console and replies with what it got. Prints that reply.
 */
$run = ripht_process_run();
if (($run['ok'] ?? false) !== true) {
    echo json_encode(['run' => $run], JSON_THROW_ON_ERROR);

    return;
}

$handle = $run['handle'];
$init = pack('N', 2) . 'go';
while ($init !== '') {
    $written = ripht_fd_write($handle, $init);
    if (($written['ok'] ?? false) !== true) {
        echo json_encode(['write' => $written], JSON_THROW_ON_ERROR);

        return;
    }
    $init = substr($init, $written['written']);
}

$reply = '';
while (true) {
    $read = ripht_fd_read($handle, 65536);
    if (($read['ok'] ?? false) !== true || $read['data'] === '') {
        break;
    }
    $reply .= $read['data'];
}
pcntl_waitpid($run['pid'], $status);

echo json_encode([
    'child_exit' => pcntl_wexitstatus($status),
    'reply' => strlen($reply) >= 4 ? json_decode(substr($reply, 4), true) : null,
], JSON_THROW_ON_ERROR);
