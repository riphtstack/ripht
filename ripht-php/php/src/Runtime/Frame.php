<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Native\ReactorFault;

/**
 * The wire envelope for Rust-owned forking: the byte-identical `ripht-php-worker`
 * protocol v7 frame — `[u32 big-endian length][body]`. The body is the versioned
 * JSON of the init frame (parent → child) or the reply frame (child → parent); this
 * class owns only the framing, never the body's meaning (see {@see ProcessCodec}).
 *
 * Reading loops over reactor readiness: it parks on the handle, drains what is ready,
 * and returns once a full frame is buffered — so a partial socket read never yields a
 * truncated body. A socket EOF before a complete frame reads as `null`: the peer died
 * before finishing its frame (a child killed pre-reply), which the caller maps to a
 * `HostFault`, never a hang.
 */
final class Frame
{
    /** The largest single reactor read; frames stream in across as many as needed. */
    private const int CHUNK = 65536;

    /** Wrap a body in the length-prefixed envelope. */
    public static function encode(string $body): string
    {
        return pack('N', strlen($body)) . $body;
    }

    /**
     * Read exactly one length-prefixed frame from `$handle`, parking on readable
     * until the whole frame arrives. Returns the body, or `null` on EOF before a
     * complete frame (the peer closed early).
     */
    public static function read(Scheduler $scheduler, int $handle): ?string
    {
        $buffer = '';
        $need = null;
        while (true) {
            if ($need === null && strlen($buffer) >= 4) {
                /** @var array{1: int} $header */
                $header = unpack('N', substr($buffer, 0, 4));
                $need = 4 + $header[1];
            }
            if ($need !== null && strlen($buffer) >= $need) {
                return substr($buffer, 4, $need - 4);
            }
            $scheduler->parkOnReadable($handle);
            $chunk = $scheduler->fdRead($handle, self::CHUNK);
            if ($chunk === '') {
                return null;
            }
            $buffer .= $chunk;
        }
    }

    /**
     * Write a body as a full frame over `$handle`, looping until every byte of the
     * envelope is sent (a short `send` on a full socket buffer is retried) — the
     * flush-before-hard-exit the child owes and the complete init the parent owes.
     */
    public static function write(Scheduler $scheduler, int $handle, string $body): void
    {
        $data = self::encode($body);
        $total = strlen($data);
        $offset = 0;
        while ($offset < $total) {
            $written = $scheduler->fdWrite($handle, substr($data, $offset));
            if ($written <= 0) {
                throw new ReactorFault('frame_write_short');
            }
            $offset += $written;
        }
    }
}
