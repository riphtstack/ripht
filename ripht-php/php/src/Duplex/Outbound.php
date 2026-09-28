<?php

declare(strict_types=1);

namespace Ripht\Duplex;

/**
 * The outbound delivery policy of a {@see \Ripht\Duplex} channel — how PHP's commands
 * are queued toward the endpoint. Inbound is ALWAYS lossless-bounded and never appears
 * here: only the outbound side chooses between dropping stale and never dropping.
 */
enum Outbound
{
    /**
     * A single pending slot, REPLACED on each `emit` — a newer command supersedes an
     * unsent older one (drop stale), and `emit` never blocks. The right policy for a
     * render/frame stream where only the latest state matters (console's transport).
     */
    case CoalesceLatest;

    /**
     * A bounded FIFO — every command is delivered in order, none dropped. A full queue
     * makes `emit` PARK the caller (backpressure) until the loop drains a slot. The right
     * policy for a command stream where each command must arrive.
     */
    case Lossless;
}
