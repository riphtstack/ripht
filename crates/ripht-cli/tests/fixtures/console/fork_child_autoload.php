<?php

declare(strict_types=1);

namespace TestChild;

/**
 * A stand-in for the runtime library's fork-child entry, installed as the test application's
 * `vendor/autoload.php`. The child reads the parent's init frame, opens the console the way any script
 * would, and replies with what the handler answered.
 */
final class Entry
{
    public static function main(): int
    {
        require __DIR__ . '/../duplex.php';

        $handle = (int) getenv('RIPHT_CHILD_HANDLE');
        if (readFrame($handle) === null) {
            return 95;
        }

        $config = file_get_contents(__DIR__ . '/../session-config.json');
        $body = json_encode(\consoleExchange($config === false ? '' : $config), JSON_THROW_ON_ERROR);

        return writeFrame($handle, $body) ? 0 : 94;
    }
}
