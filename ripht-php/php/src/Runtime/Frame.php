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

    /**
     * The largest frame body accepted. A length prefix past this is a corrupt or hostile
     * stream (an absurd length), not a real frame: a length-delimited stream carries no
     * sync marker to skip to the next boundary, so the ONLY safe response is to close the
     * channel — {@see tryTake} throws and the caller closes the handle. Generous enough
     * (64 MiB) that no legitimate init/reply/duplex frame approaches it, so the guard only
     * ever fires on corruption, never on a large-but-valid body.
     */
    public const int MAX_BODY = 67108864;

    /** Wrap a body in the length-prefixed envelope. */
    public static function encode(string $body): string
    {
        return pack('N', strlen($body)) . $body;
    }

    /**
     * Pop ONE complete length-delimited frame off the FRONT of `$buffer` (advancing it in
     * place), or return `null` when a whole frame has not arrived yet. Safe to call
     * repeatedly on a PERSISTENT (never-ending) stream — once per complete frame, leaving
     * any partial tail buffered. A body length past {@see MAX_BODY} is a corrupt/hostile
     * stream: it throws {@see ReactorFault} the instant the 4-byte header is seen (before
     * buffering the absurd body), and the caller closes the handle — a length-delimited
     * stream cannot resync mid-stream.
     */
    public static function tryTake(string &$buffer): ?string
    {
        if (strlen($buffer) < 4) {
            return null;
        }
        /** @var array{1: int} $header */
        $header = unpack('N', substr($buffer, 0, 4));
        $bodyLen = $header[1];
        if ($bodyLen > self::MAX_BODY) {
            throw new ReactorFault("frame_too_large: {$bodyLen}");
        }
        $need = 4 + $bodyLen;
        if (strlen($buffer) < $need) {
            return null;
        }
        $body = substr($buffer, 4, $bodyLen);
        $buffer = substr($buffer, $need);

        return $body;
    }

    /**
     * Read exactly one length-prefixed frame from `$handle`, parking on readable
     * until the whole frame arrives. Returns the body, or `null` on EOF before a
     * complete frame (the peer closed early). An absurd length prefix is a
     * {@see ReactorFault} via {@see tryTake}, never an unbounded buffer or a wedge.
     */
    public static function read(Scheduler $scheduler, int $handle): ?string
    {
        $buffer = '';
        while (true) {
            $frame = self::tryTake($buffer);
            if ($frame !== null) {
                return $frame;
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
     *
     * It never parks on writability, so it is correct only on a BLOCKING handle — the fork
     * socketpair stays blocking by design for exactly this. A non-blocking handle (a duplex)
     * drains through {@see \Ripht\Duplex}'s writable-armed loop instead.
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
