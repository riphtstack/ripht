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
