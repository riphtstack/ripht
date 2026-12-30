<?php

declare(strict_types=1);

/**
 * Draws one message on the alternate screen, then waits or ends the way the first argument names, with
 * status 4. Given `child` as the second argument, a `pcntl_fork` child holds a copy of the console's
 * socket until the file `stop` exists. Given `in_child` as the first, a `pcntl_fork` child does all that.
 */
require __DIR__ . '/frames.php';

[, $end, $child] = $argv + [2 => null];
if ($end === 'in_child' && ($childId = pcntl_fork()) !== 0) {
    pcntl_waitpid($childId, $status);
    exit(pcntl_wexitstatus($status));
}

$config = json_decode((string) file_get_contents(__DIR__ . '/session-config.json'), true, flags: JSON_THROW_ON_ERROR);
$console = ripht_duplex_open('console')['handle'];
writeFrame($console, json_encode(['mode' => 'alt'] + $config, JSON_THROW_ON_ERROR));
readFrame($console);

$startChild = static function (): int {
    $childId = pcntl_fork();
    if ($childId === -1) {
        exit(7);
    }
    if ($childId === 0) {
        $deadline = microtime(true) + 30;
        while (!file_exists('stop') && microtime(true) < $deadline) {
            usleep(5_000);
        }
        exit(0);
    }

    return $childId;
};
if ($child !== null) {
    $startChild();
}

writeFrame($console, json_encode([
    'v' => 3,
    'elements' => [['kind' => 'message', 'tone' => 'success', 'text' => 'drawn by ' . getmypid(), 'hint' => null]],
], JSON_THROW_ON_ERROR));

$waitForStream = static function (): void {
    $streams = stream_socket_pair(STREAM_PF_UNIX, STREAM_SOCK_STREAM, 0);
    $read = [$streams[0]];
    $write = $except = null;
    @stream_select($read, $write, $except, 30);
};
$endChild = static function () use ($startChild): void {
    for ($count = 0; $count < 1_000; $count++) {
        $childId = $startChild();
        posix_kill($childId, SIGHUP);
        pcntl_waitpid($childId, $status);
        pcntl_wtermsig($status) === SIGHUP || exit(5);
    }
};
$waitForChildren = static function () use ($startChild): void {
    touch('stop');
    $exits = [];
    for ($count = 0; $count < 3; $count++) {
        $started = microtime(true);
        pcntl_waitpid($startChild(), $status);
        $exits[] = microtime(true) - $started;
    }
    min($exits) < 0.5 || exit(6);
};
$waitForLock = static function (): void {
    [$held, $wanted] = [fopen(__FILE__, 'r'), fopen(__FILE__, 'r')];
    flock($held, LOCK_EX);
    flock($wanted, LOCK_EX) || touch('interrupted');
    sleep(30);
};
match ($end) {
    'exit', 'in_child' => null,
    'close' => ripht_fd_close($console),
    'sleep' => sleep(30),
    'usleep' => usleep(30_000_000),
    'stream_select' => $waitForStream(),
    'flock' => $waitForLock(),
    'hang_up_child' => $endChild(),
    'wait_for_children' => $waitForChildren(),
};
exit(4);
