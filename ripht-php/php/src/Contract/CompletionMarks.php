<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * The derived accessors every Completion variant shares. Identity and the raw
 * start/end marks come straight from each variant's own promoted properties
 * (they satisfy the interface's `{ get; }` requirements directly), and `$status`
 * is per-variant; this trait supplies only what is computed from them, so nothing
 * here is a pass-through hook.
 */
trait CompletionMarks
{
    public int $durationNs { get => $this->endedNs - $this->startedNs; }

    public bool $ok { get => $this->status === CompletionStatus::Completed; }

    public bool $failed {
        get => $this->status === CompletionStatus::Threw
            || $this->status === CompletionStatus::HostFault;
    }

    public bool $cancelled { get => $this->status === CompletionStatus::Cancelled; }

    public bool $threw { get => $this->status === CompletionStatus::Threw; }

    public bool $hostFaulted { get => $this->status === CompletionStatus::HostFault; }

    public function valueOr(mixed $default): mixed
    {
        return $this instanceof Completed ? $this->value : $default;
    }

    public function value(): mixed
    {
        if ($this instanceof Completed) {
            return $this->value;
        }

        throw new \LogicException(
            'Completion::value() called on a non-Completed completion; check $ok or use valueOr()',
        );
    }
}
