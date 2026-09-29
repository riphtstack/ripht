<?php

declare(strict_types=1);

require __DIR__ . '/frames.php';

$opened = ripht_duplex_open('echo');

if (($opened['ok'] ?? false) !== true) {
    echo json_encode(['opened' => $opened]);

    exit(1);
}

$buffer = '';
frame_write($opened['handle'], 'events=0');
$reply = frame_read($opened['handle'], $buffer);
ripht_fd_close($opened['handle']);

echo json_encode(['reply' => $reply]);
