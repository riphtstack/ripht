<?php

declare(strict_types=1);

namespace Ripht\Duplex;

/**
 * The policy a {@see \Ripht\Duplex} channel is opened under: the outbound delivery mode
 * and its bound, the inbound lossless-bounded capacity, and the per-endpoint MAC flag.
 * Constructed through the named factories so the two outbound modes read at the call
 * site ({@see coalesceLatest} / {@see lossless}).
 *
 * Asymmetric by design: OUTBOUND chooses coalesce-latest (drop stale, non-blocking) OR
 * lossless (bounded FIFO, backpressure); INBOUND is ALWAYS lossless-bounded — an event
 * from the endpoint is never coalesced or dropped, the source is backpressured instead.
 *
 * MAC is per-endpoint and OFF for a LOCAL endpoint (writing the private fd already means
 * you are inside the process, so a per-message MAC is marginal — the same reasoning as
 * CONTRACT.md § operation fingerprint). It is a FORWARD HOOK for a REMOTE endpoint over
 * untrusted transit, where every framed body would carry an operation fingerprint; the
 * remote path is NOT built here. The sandbox `echo` endpoint is local, so MAC is off.
 */
final class Policy
{
    private function __construct(
        public private(set) Outbound $outbound,
        public private(set) int $outboundCapacity,
        public private(set) int $inboundCapacity,
        public private(set) bool $mac,
    ) {}

    /**
     * Coalesce-latest outbound: one pending slot, replaced on each `emit` (drop stale,
     * never blocks). Inbound stays lossless-bounded at `$inboundCapacity`.
     */
    public static function coalesceLatest(int $inboundCapacity = 256, bool $mac = false): self
    {
        return new self(Outbound::CoalesceLatest, 1, max(1, $inboundCapacity), $mac);
    }

    /**
     * Lossless outbound: a bounded FIFO of `$outboundCapacity`, a full queue backpressures
     * `emit`. Inbound stays lossless-bounded at `$inboundCapacity`.
     */
    public static function lossless(int $outboundCapacity = 64, int $inboundCapacity = 256, bool $mac = false): self
    {
        return new self(Outbound::Lossless, max(1, $outboundCapacity), max(1, $inboundCapacity), $mac);
    }
}
