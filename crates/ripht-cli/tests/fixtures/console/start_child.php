<?php

declare(strict_types=1);

/**
 * Starts one `ripht_process_run` child, whose stand-in `TestChild\Entry` (the application's
 * `vendor/autoload.php`) opens the console and replies with what it got. Prints that reply.
 */
require __DIR__ . '/frames.php';

$run = ripht_process_run();
if (($run['ok'] ?? false) !== true) {
    echo json_encode(['run' => $run], JSON_THROW_ON_ERROR);

    return;
}

writeFrame($run['handle'], 'go');
$reply = readFrame($run['handle']);
pcntl_waitpid($run['pid'], $status);

echo json_encode([
    'child_exit' => pcntl_wexitstatus($status),
    'reply' => $reply === null ? null : json_decode($reply, true, flags: JSON_THROW_ON_ERROR),
], JSON_THROW_ON_ERROR);
