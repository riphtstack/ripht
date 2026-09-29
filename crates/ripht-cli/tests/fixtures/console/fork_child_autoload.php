<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * A stand-in for the runtime library's fork-child entry, installed as the test application's
 * `vendor/autoload.php`. The child reads the parent's init frame, opens the console the way any script
 * would, and replies with what the handler answered.
 */
final class ForkChild
{
    public static function main(): int
    {
        $handle = (int) getenv('RIPHT_FORK_CHILD_HANDLE');
        $prefix = ripht_fd_read($handle, 4);
        if (($prefix['ok'] ?? false) !== true || strlen($prefix['data']) !== 4) {
            return 95;
        }
        ripht_fd_read($handle, unpack('N', $prefix['data'])[1]);

        require __DIR__ . '/../duplex.php';
        $config = file_get_contents(__DIR__ . '/../session-config.json');
        $body = json_encode(\console_exchange($config === false ? '' : $config), JSON_THROW_ON_ERROR);

        $frame = pack('N', strlen($body)) . $body;
        while ($frame !== '') {
            $written = ripht_fd_write($handle, $frame);
            if (($written['ok'] ?? false) !== true) {
                return 94;
            }
            $frame = substr($frame, $written['written']);
        }

        return 0;
    }
}
