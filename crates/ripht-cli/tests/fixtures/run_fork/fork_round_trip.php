<?php

declare(strict_types=1);

/**
 * The parent side of one `ripht_process_run` fork: send one init frame carrying a
 * wire minted here, read the child's one reply frame, reap the child, and print
 * what both sides saw as JSON.
 */
function readExact(int $handle, int $length): ?string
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

$run = ripht_process_run();

if (($run['ok'] ?? false) !== true) {
    echo json_encode(['run' => $run]);

    return;
}

$body = 'ripht-run-wire-body';
$mint = ripht_fingerprint_mint($body);
$init = json_encode(['body' => $body, 'fp' => $mint['fp'] ?? '']);
$frame = pack('N', strlen($init)) . $init;

while ($frame !== '') {
    $written = ripht_fd_write($run['handle'], $frame);

    if (($written['ok'] ?? false) !== true) {
        echo json_encode(['run' => $run, 'write' => $written]);

        return;
    }

    $frame = substr($frame, $written['written']);
}

$prefix = readExact($run['handle'], 4);
$reply = $prefix === null ? null : readExact($run['handle'], unpack('N', $prefix)[1]);

pcntl_waitpid($run['pid'], $status);

$reply = $reply === null ? null : json_decode($reply, true);

echo json_encode([
    'run' => ['ok' => true],
    'parent_mint' => $mint,
    'reply' => $reply,
    'child_exit' => pcntl_wexitstatus($status),
    'variables_of_the_child_only' => array_values(array_diff($reply['variables'] ?? [], array_keys(getenv()))),
]);
