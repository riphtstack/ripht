<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * A bounded, backpressuring, cancellation-aware, select-able fiber-to-fiber
 * channel — a SCHEDULER construct (no new native): in-memory buffer + park/resume
 * for same-thread, socketpair for cross-fork wake. A producer hands values to a
 * consumer without blocking on completion (the streaming primitive:
 * WebSocket / SSE / agent turns). Selection across channels is a scheduler
 * primitive (see SURFACE.md).
 *
 * @template T
 */
interface Channel
{
    /**
     * Send a value; PARKS (backpressure) if the bounded buffer is full. A cancelled
     * context releases a parked send as an event (never hangs).
     *
     * @param T $value
     */
    public function send(mixed $value): void;

    /**
     * Try to send a value WITHOUT ever blocking: enqueue and return `true` when the
     * bounded buffer (or a waiting receiver) can take it now, else return `false`. It
     * NEVER parks and NEVER throws — a full buffer returns `false` (the caller decides
     * to drop or retry), and a closed channel also returns `false` (a vanished
     * consumer must not fault the sender). The non-blocking dual of `send`, for a
     * producer that must make progress regardless of the consumer (progress reporting,
     * latest-state telemetry).
     *
     * @param T $value
     */
    public function offer(mixed $value): bool;

    /**
     * Receive the next value; PARKS if empty. Throws `ChannelClosed` once the
     * channel is closed AND drained.
     *
     * @return T
     */
    public function receive(): mixed;

    /** Close the send side; receivers drain the buffer, then get `ChannelClosed`. */
    public function close(): void;

    public function isClosed(): bool;
}
