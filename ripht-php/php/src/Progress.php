<?php

declare(strict_types=1);

namespace Ripht;

/**
 * One opaque progress update flowing UP a scope subtree — the value type of a
 * `Channel<Progress>` a work reports to while it runs. This is the OUTPUT edge, the
 * dual of the carried value's INPUT edge: `carried()` flows a consumer's services
 * DOWN for the work to read; a progress update flows UP for the consumer to read.
 *
 * `source` is the reporting scope's `spl_object_id()` — a MECHANISM-owned provenance
 * discriminator, not a consumer field. When many descendants report to ONE fan-in
 * sink, the consumer groups an otherwise-anonymous `body` by `source` to tell which
 * scope sent it.
 *
 * DEMUX LIFETIME CONTRACT — `source` is unique only among CONCURRENTLY-LIVE scopes,
 * NOT stable over time: PHP RECYCLES an `spl_object_id` once its scope is freed, so a
 * finished scope's id can later be reused by a DIFFERENT scope. A consumer must
 * therefore tie a source's demux state to that source's scope COMPLETION — retire the
 * per-source state (a TUI card, an accumulator) when that source's work finishes —
 * or a recycled id will mis-map a new scope's updates onto a dead source's state.
 * Within one active tree the reporting scopes are all alive, so their ids are stable
 * and distinct there; the id is IN-PROCESS-VALID ONLY, which is also why it never
 * needs to survive a worker process (a live `Channel` cannot cross one).
 *
 * `body` is FULLY OPAQUE and consumer-owned — a percent, a step count, a domain
 * event, anything. Core never interprets it, exactly as it never inspects `carried()`.
 */
final readonly class Progress
{
    /**
     * @param int $source the reporting scope's `spl_object_id()`, stamped by core (a
     *        work never constructs a `Progress` — provenance integrity means core owns
     *        `source`); in-process-valid only
     * @param mixed $body the fully opaque, consumer-owned payload
     */
    public function __construct(
        public int $source,
        public mixed $body,
    ) {}
}
