<?php

declare(strict_types=1);

namespace Ripht\Contract;

use Ripht\Outcome\CompletionStatus;

/**
 * The raw completion signal — a tagged sum, FOUR variants:
 *   Completed | Cancelled | Threw | HostFault.
 *
 * The mechanism catches; the consumer classifies. `Threw` (unit-body throw) is
 * the consumer's to map into its outcome model; `HostFault` (scheduler/reactor/
 * host failure) is NOT a unit outcome — the consumer routes it to supervision,
 * never into a finish. Every variant carries the Projectable identity (when
 * present) and monotonic start/end marks.
 *
 * The outcome reads through properties — `$c->status`, `$c->ok`, `$c->failed`,
 * `$c->cancelled` — with no `instanceof` ladder; the value comes out through
 * `value()`/`valueOr()`, with no `$c->value->value` double-unwrap. `instanceof`
 * remains available for a consumer that wants the variant's own extra data
 * (`Threw::$provenance`, `Cancelled::$cause`).
 */
interface Completion
{
    public ?string $identity { get; }

    public int $startedNs { get; }

    public int $endedNs { get; }

    public int $durationNs { get; }

    public CompletionStatus $status { get; }

    public bool $ok { get; }

    public bool $failed { get; }

    public bool $cancelled { get; }

    public bool $threw { get; }

    public bool $hostFaulted { get; }

    /** The value on success, else `$default` — the total, never-throwing reader. */
    public function valueOr(mixed $default): mixed;

    /**
     * The value on success, for a call site that has already established success
     * (checked `$ok`) and wants it without a default.
     *
     * @throws \LogicException when the completion is not `Completed`
     */
    public function value(): mixed;

    /**
     * A normalized failure message on any non-success — the mirror of `value()`.
     * Not a monadic `E`; the failure variants carry different payloads, so this
     * flattens them to one string for logging and display.
     *
     * @throws \LogicException when the completion IS `Completed`
     */
    public function err(): string;

    /** The failure message on any non-success, else `$default` — the mirror of `valueOr()`. */
    public function errOr(mixed $default): mixed;
}
