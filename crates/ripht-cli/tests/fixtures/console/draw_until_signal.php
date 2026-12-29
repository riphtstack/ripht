<?php

declare(strict_types=1);

/**
 * Draws one message on the alternate screen and keeps it there until a signal arrives. Given a signal
 * number, PHP catches that signal itself, closes the console and exits with status 7. Given `stuck`,
 * it draws until nobody reads the terminal anymore, then writes its process id to the file `stuck`.
 */
$isStuck = false;
$sendFrame = static function (int $handle, array $frame) use (&$isStuck): void {
    $body = json_encode($frame, JSON_THROW_ON_ERROR);
    $unsent = pack('N', strlen($body)) . $body;
    $deadline = microtime(true) + 1;
    while ($unsent !== '' && !$isStuck) {
        $unsent = substr($unsent, ripht_fd_write($handle, $unsent)['written'] ?? 0);
        $isStuck = microtime(true) > $deadline;
    }
};
$message = static fn(string $text): array => [
    'v' => 3,
    'elements' => [['kind' => 'message', 'tone' => 'success', 'text' => $text, 'hint' => null]],
];

$config = json_decode((string) file_get_contents(__DIR__ . '/session-config.json'), true, flags: JSON_THROW_ON_ERROR);
$console = ripht_duplex_open('console')['handle'];

if (ctype_digit($argv[1] ?? '')) {
    pcntl_async_signals(true);
    pcntl_signal((int) $argv[1], static function () use ($console): never {
        ripht_fd_close($console);
        exit(7);
    });
}

$sendFrame($console, ['mode' => 'alt'] + $config);
while ((ripht_fd_read($console, 65_536)['data'] ?? '') === '') {
    usleep(1_000);
}
$sendFrame($console, $message('drawn by ' . getmypid()));

while (($argv[1] ?? '') === 'stuck' && !$isStuck) {
    $sendFrame($console, $message(str_repeat(uniqid(), 1_000)));
}
if ($isStuck) {
    file_put_contents('stuck.new', getmypid());
    rename('stuck.new', 'stuck');
}
while (true) {
    usleep(10_000);
}
