<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Contract\Transport;
use Ripht\Runtime\Scheduler;

/**
 * A cancellable remote request over the reactor — the general `Transport` on
 * `Net::connect`. It connects, writes the request body, and PARKS reading the
 * response (straight-line, no await); other fibers run meanwhile. The ambient
 * context's deadline cancels an in-flight read as an event (client-abort) — the
 * park throws, `finally` closes the handle, and the calling work settles
 * `Cancelled`. Framework-agnostic: an HTTP client, a classification API, or any
 * remote call rides it. (A real HTTP codec lives above this; the fixture tests
 * exercise the reactor mechanics without a live call.)
 */
final class SocketTransport implements Transport
{
    public function request(array $request): array
    {
        $host = is_string($request['host'] ?? null) ? $request['host'] : '127.0.0.1';
        $port = is_int($request['port'] ?? null) ? $request['port'] : 0;
        $tls = (bool) ($request['tls'] ?? false);
        $body = is_string($request['body'] ?? null) ? $request['body'] : '';

        $scheduler = Scheduler::current();
        $handle = Net::connect($host, $port, $tls);
        try {
            if ($body !== '') {
                /** Every byte, parking on backpressure. */
                Io::writeAll($handle, $body);
            }

            /** Read to EOF; deadline-cancellable. */
            return ['body' => Io::readAll($handle)];
        } finally {
            $scheduler->closeHandle($handle);
        }
    }
}
