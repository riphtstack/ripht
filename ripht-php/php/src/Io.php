<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Runtime\Scheduler;

/**
 * Transparent I/O over reactor handles. Every method PARKS the running fiber
 * until the handle is ready and returns straight-line — no await; other fibers
 * run while it waits. `read`/`write` are the single low-level ops; one call of
 * either under-delivers on a full or non-blocking socket buffer, so `writeAll`,
 * `readAll`, and `readExactly` are the loop-until-done guarantees a foundational
 * library owes a caller that needs every byte.
 */
final class Io
{
    private const int CHUNK = 65536;

    public static function read(int $handle, int $max = self::CHUNK): string
    {
        $scheduler = Scheduler::current();
        $scheduler->parkOnReadable($handle);

        return $scheduler->fdRead($handle, $max);
    }

    public static function write(int $handle, string $data): int
    {
        return Scheduler::current()->fdWrite($handle, $data);
    }

    /**
     * Write EVERY byte of `$data`, returning the total written (always
     * `strlen($data)`). A single `write` accepts only what fits the socket
     * buffer, so this parks on writable — cancel-aware backpressure, a context
     * deadline releases the park as a throw — and writes the still-unwritten
     * remainder each turn, advancing by the count the reactor accepted, until
     * nothing is left. A blocking socketpair reports writable at once; a
     * non-blocking net socket parks between partial writes while the peer drains.
     */
    public static function writeAll(int $handle, string $data): int
    {
        $scheduler = Scheduler::current();
        $total = strlen($data);
        $sent = 0;
        while ($sent < $total) {
            $scheduler->parkOnWritable($handle);
            $sent += $scheduler->fdWrite($handle, substr($data, $sent));
        }

        return $sent;
    }

    /**
     * Read to EOF: park on readable and append each chunk until the reactor
     * returns `''` (the peer closed), then return the whole accumulation.
     */
    public static function readAll(int $handle): string
    {
        $scheduler = Scheduler::current();
        $data = '';
        while (true) {
            $scheduler->parkOnReadable($handle);
            $chunk = $scheduler->fdRead($handle, self::CHUNK);
            if ($chunk === '') {
                break;
            }
            $data .= $chunk;
        }

        return $data;
    }

    /**
     * Read exactly `$len` bytes, parking as needed. Throws when the peer closes
     * before `$len` is collected — a short stream is a real error the caller must
     * see, never a silent truncation.
     *
     * @throws \RuntimeException on a negative length, or on EOF before `$len` bytes
     */
    public static function readExactly(int $handle, int $len): string
    {
        if ($len < 0) {
            throw new \RuntimeException("Io::readExactly needs a non-negative length, got {$len}");
        }
        $scheduler = Scheduler::current();
        $data = '';
        while (strlen($data) < $len) {
            $scheduler->parkOnReadable($handle);
            $chunk = $scheduler->fdRead($handle, $len - strlen($data));
            if ($chunk === '') {
                $got = strlen($data);

                throw new \RuntimeException("Io::readExactly hit EOF after {$got} of {$len} bytes");
            }
            $data .= $chunk;
        }

        return $data;
    }

    public static function accept(int $handle): int
    {
        throw new \LogicException('Io::accept is RESERVED: a server accept loop needs a listener/accept native that the ripht_* floor does not yet provide');
    }
}
