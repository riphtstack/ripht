<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * The derived accessors every Completion variant shares. Identity and the raw
 * start/end marks come straight from each variant's own promoted properties
 * (they satisfy the interface's `{ get; }` requirements directly), and `$status`
 * is per-variant; this trait supplies what is computed from them, plus the total
 * readers (`valueOr`/`errOr`). The one genuinely per-variant reader, `err()`, is
 * abstract here and declared on each variant.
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
        if ($this instanceof Completed) {
            return $this->value;
        }

        return $this->resolveDefault($default);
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

    /**
     * A normalized, human-readable failure message — the mirror of `value()`.
     *
     * Declared here, IMPLEMENTED PER VARIANT: each failing completion owns the
     * shape of its own message (`Threw` a class+message, `Cancelled` a
     * cause+detail, `HostFault` a reason), and `Completed` throws — there is no
     * failure to read. Deliberately NOT a monadic `E`: the payloads differ, so a
     * single typed error would lose information or force a union every caller
     * re-narrows; this flattens to one string for logging and display, and a
     * richer typed `Result<T, E>` is a consumer's to layer on top (consumer does, on
     * PHP 8.6). Abstract rather than a centralized `match` so a new variant is
     * FORCED to declare its own message instead of silently hitting a fallthrough.
     *
     * @throws \LogicException on `Completed` (no failure to read; check `$failed`)
     */
    abstract public function err(): string;

    /**
     * The failure message on any non-success, else `$default` — the total,
     * never-throwing mirror of `valueOr()`. A `Completed` completion has no
     * failure, so `$default` stands in (a callable default is evaluated lazily and
     * handed the completion).
     */
    public function errOr(mixed $default): mixed
    {
        return $this instanceof Completed ? $this->resolveDefault($default) : $this->err();
    }

    /**
     * A CALLABLE default is evaluated lazily and handed this completion, so a
     * caller can branch on the outcome; every other default is returned as-is.
     * `is_callable` (never `instanceof \Closure`) so every callable form is
     * honored — a function-name string, a `[$object, 'method']` pair, an
     * `__invoke` object, first-class callable syntax — not just closures.
     */
    private function resolveDefault(mixed $default): mixed
    {
        return is_callable($default) ? $default($this) : $default;
    }
}
