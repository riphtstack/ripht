<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Native\ReactorFault;
use Ripht\Runtime\Scheduler;

/**
 * Transparent outbound networking. `Net::connect` establishes a connection in Rust
 * and returns an opaque reactor handle (no raw fd) that behaves like any reactor
 * handle — pass it to `Io::read` / `Io::write`, and a parked read releases on the
 * ambient context's deadline (client-abort). The connect itself is straight-line;
 * no await.
 *
 * Closed-by-default under a DETERMINISTIC runtime: a real outbound connection is an
 * un-fixtured external effect, so `connect` refuses it with a `ReactorFault` (surfaced
 * as a `HostFault` by supervision) instead of reaching the network. An accidental real
 * connect in a test therefore fails loudly rather than escaping the test — a test drives
 * transport over an in-process fixture socketpair (`Scheduler::pipe()` + `Io`) instead,
 * which is allowed. `Clock`/`Time` are already virtual in that mode, so this is the one
 * effect entry point the guard has to close.
 */
final class Net
{
    /**
     * Connect and return a ready handle. The reactor's connect is non-blocking: it
     * hands back the handle BEFORE the socket finishes connecting, so this parks on
     * writability (the connect-complete signal) and then confirms the outcome. A
     * context deadline that fires while the connect is in flight releases the
     * writable park as a `CancelSignal`, so a black-holed connect settles
     * `Cancelled` on the deadline instead of hanging. A refused connection surfaces
     * as a `ReactorFault` → `HostFault`; classifying connect-refused as its own
     * outcome (distinct from a mid-stream reactor fault) is a possible later
     * refinement.
     *
     * On any failure before the connection is established, the half-open handle is
     * closed here before the signal/fault propagates — the caller never received it
     * to close itself, so leaving it open would leak an fd.
     */
    public static function connect(string $host, int $port, bool $tls = false): int
    {
        $scheduler = Scheduler::current();
        if ($scheduler->isDeterministic()) {
            throw new ReactorFault(sprintf(
                'net_connect_closed_deterministic: an outbound connect to %s:%d is closed by default in a '
                . 'deterministic runtime; fixture the transport with Scheduler::pipe() + Io instead',
                $host,
                $port,
            ));
        }
        $handle = $scheduler->connect($host, $port, $tls);
        try {
            $scheduler->parkOnWritable($handle);
            $scheduler->connectResult($handle);
        } catch (\Throwable $error) {
            $scheduler->closeHandle($handle);

            throw $error;
        }

        return $handle;
    }
}
