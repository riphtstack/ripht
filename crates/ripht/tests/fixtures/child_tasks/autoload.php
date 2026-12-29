<?php

declare(strict_types=1);

namespace TestChild;

use function chdir, count, getcwd, getenv, ripht_fd_read, ripht_fd_write, ripht_process_run, sys_get_temp_dir;

/** A child entry that does the task its parent names and responds with text. */
final class Tasks
{
    public static function main(): int
    {
        $handle = (int) getenv('RIPHT_CHILD_HANDLE');
        $task = ripht_fd_read($handle, 64)['data'] ?? '';

        ripht_fd_write($handle, match ($task) {
            'directory' => (string) getcwd(),
            'nested directory' => self::nestedDirectory(),
            'nested count' => (string) self::nestedCount(),
            'wait' => self::waitForClose($handle),
            default => "unknown task: {$task}",
        });

        return 0;
    }

    /** The directory a nested child starts in after this child left its own. */
    private static function nestedDirectory(): string
    {
        chdir(sys_get_temp_dir());
        $child = self::start('directory');

        return $child === null ? 'refused' : ripht_fd_read($child, 4096)['data'];
    }

    /** How many of nine nested children start while the ones before them run. */
    private static function nestedCount(): int
    {
        $children = [];
        while (count($children) < 9 && ($child = self::start('wait')) !== null) {
            $children[] = $child;
        }

        return count($children);
    }

    /** Runs until the parent closes its end. */
    private static function waitForClose(int $handle): string
    {
        ripht_fd_read($handle, 1);

        return '';
    }

    private static function start(string $task): ?int
    {
        $run = ripht_process_run();
        if (!isset($run['handle'])) {
            return null;
        }
        ripht_fd_write($run['handle'], $task);

        return $run['handle'];
    }
}
