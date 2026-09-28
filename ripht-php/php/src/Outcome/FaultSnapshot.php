<?php

declare(strict_types=1);

namespace Ripht\Outcome;

/**
 * The RECORDED-VALUE form of a throwable a teardown hook raised — handed to the
 * Runtime's `onTeardownFault` diagnostic sink instead of the live `\Throwable`.
 *
 * Two laws make this a value, not a throwable:
 *   - Fault-is-not-Throwable: a defect that escaped becomes a recorded value the
 *     consumer reads, exactly as {@see Threw} carries an escaped unit-body throw as
 *     data rather than re-raising it.
 *   - Egress safety: a live `\Throwable`'s `getTrace()` carries the ARGUMENT VALUES
 *     of every frame — the very values the crossing is careful to drop. A sink that
 *     logs or stores what it receives would re-expose secrets/PII. So the frames come
 *     from {@see Threw::framesFrom}, which field-selects `file`/`line`/`function` and
 *     drops `args`/`object`.
 */
final readonly class FaultSnapshot
{
    /**
     * @param list<array{file: string, line: int, function: string}> $frames code
     *        locations only — `args`/`object` dropped, so no argument value can leak
     *        through a diagnostic that logs or stores this snapshot
     */
    public function __construct(
        public string $class,
        public string $message,
        public array $frames,
    ) {}

    public static function fromThrowable(\Throwable $fault): self
    {
        return new self(
            $fault::class,
            $fault->getMessage(),
            Threw::framesFrom($fault),
        );
    }
}
