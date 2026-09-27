<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Runtime\Scheduler;

/**
 * Transparent I/O over reactor handles. `read` PARKS the running fiber until the
 * handle is readable and returns the bytes — straight-line, no await; other fibers
 * run while it waits. The caller writes `$data = Io::read($h)` exactly as if it
 * were blocking, and the scheduler does the rest.
 */
final class Io
{
    public static function read(int $handle, int $max = 65536): string
    {
        $scheduler = Scheduler::current();
        $scheduler->parkOnReadable($handle);

        return $scheduler->fdRead($handle, $max);
    }

    public static function write(int $handle, string $data): int
    {
        return Scheduler::current()->fdWrite($handle, $data);
    }

    public static function accept(int $handle): int
    {
        throw new \LogicException('Io::accept lands with the network listener native (C6)');
    }
}
