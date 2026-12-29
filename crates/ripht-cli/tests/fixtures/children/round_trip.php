<?php

declare(strict_types=1);

/**
 * The parent side of one `ripht_process_run` child: send one init frame carrying a
 * wire minted here, read the child's one reply frame, reap the child, and print
 * what both sides saw as JSON.
 */
require __DIR__ . '/frames.php';

$run = ripht_process_run();

if (($run['ok'] ?? false) !== true) {
    echo json_encode(['run' => $run], JSON_THROW_ON_ERROR);

    return;
}

$body = 'ripht-run-wire-body';
$mint = ripht_fingerprint_mint($body);
writeFrame($run['handle'], json_encode(['body' => $body, 'fp' => $mint['fp'] ?? ''], JSON_THROW_ON_ERROR));
$reply = readFrame($run['handle']);

pcntl_waitpid($run['pid'], $status);

$reply = $reply === null ? null : json_decode($reply, true, flags: JSON_THROW_ON_ERROR);

echo json_encode([
    'run' => ['ok' => true],
    'parent_mint' => $mint,
    'reply' => $reply,
    'child_exit' => pcntl_wexitstatus($status),
    'variables_of_the_child_only' => array_values(array_diff($reply['variables'] ?? [], array_keys(getenv()))),
], JSON_THROW_ON_ERROR);
