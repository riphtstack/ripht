<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Runtime\Scheduler;

/**
 * Transparent outbound networking. `Net::connect` establishes a connection in Rust
 * and returns an opaque reactor handle (no raw fd) that behaves like any reactor
 * handle — pass it to `Io::read` / `Io::write`, and a parked read releases on the
 * ambient context's deadline (client-abort). The connect itself is straight-line;
 * no await.
 */
final class Net
{
    public static function connect(string $host, int $port, bool $tls = false): int
    {
        return Scheduler::current()->connect($host, $port, $tls);
    }
}
