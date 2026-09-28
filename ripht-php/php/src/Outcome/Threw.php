<?php

declare(strict_types=1);

namespace Ripht\Outcome;

use Ripht\Contract\Completion;

/**
 * The UNIT BODY threw (app/framework code). The mechanism caught it; the consumer
 * CLASSIFIES it (into its own Fault model). Provenance is raw data for that
 * classifier — did it cross a process boundary, was it a contract violation —
 * not a classified fault.
 *
 * Not a `readonly class` — the derived `CompletionMarks` hooks are virtual
 * properties and PHP forbids hooks on readonly; each stored property stays
 * `readonly` on its own.
 */
final class Threw implements Completion
{
    use CompletionMarks;

    /**
     * The cap on captured backtrace frames, mirroring {@see \Ripht\Runtime\Frame::MAX_BODY}
     * discipline: a deep stack must never bloat the reply wire frame. Frame 0 is the throw
     * site; the remaining frames are the outward `getTrace()` levels, truncated to this many
     * TOTAL.
     */
    public const int MAX_FRAMES = 50;

    public CompletionStatus $status { get => CompletionStatus::Threw; }

    /**
     * @param array{crossed_process?: bool, contract_violation?: bool} $provenance
     * @param list<array{file: string, line: int, function: string}> $frames captured
     *        `file:line` backtrace frames taken AT THE CATCH — raw data for the consumer's
     *        fault classifier/trace, NOT a classified fault. Like `$message`, the mechanism
     *        NEVER redacts these: a local crossing is trusted and the frames cross verbatim;
     *        a consumer masks file paths at its OWN egress (when it logs/stores/error-tracks).
     *        Optional and last so the existing positional construction sites stay valid.
     */
    public function __construct(
        public readonly string $class,
        public readonly string $message,
        public readonly array $provenance = [],
        public readonly ?string $identity = null,
        public readonly int $startedNs = 0,
        public readonly int $endedNs = 0,
        public readonly array $frames = [],
    ) {}

    public function err(): string
    {
        return $this->class . ': ' . $this->message;
    }

    /**
     * Build the capped `file:line` frame list from a caught throwable, AT THE CATCH. Frame 0
     * is the throw site itself — the exact `throw` line (`getFile()`/`getLine()`), paired with
     * the function it fired inside (`getTrace()[0]`); the remaining frames walk `getTrace()`
     * outward. An internal or closure frame can omit `file`/`line`, so those are zero-filled
     * (`''`/`0`) rather than dropped, keeping every call level visible. The list is truncated
     * to {@see MAX_FRAMES} so a deep stack can't bloat the wire.
     *
     * @return list<array{file: string, line: int, function: string}>
     */
    public static function framesFrom(\Throwable $defect): array
    {
        $trace = $defect->getTrace();
        $frames = [[
            'file' => $defect->getFile(),
            'line' => $defect->getLine(),
            'function' => $trace === [] ? '' : $trace[0]['function'],
        ]];
        foreach ($trace as $entry) {
            if (count($frames) >= self::MAX_FRAMES) {
                break;
            }
            /**
             * Field-SELECT `file`/`line`/`function` explicitly — never spread the entry, so
             * `getTrace()`'s `args`/`object` (argument VALUES, `$this`) can NEVER ride along.
             * A frame is code locations only. `file`/`line` are absent for an internal or
             * closure frame, so they are zero-filled (`''`/`0`), keeping every level visible.
             */
            $frames[] = [
                'file' => $entry['file'] ?? '',
                'line' => $entry['line'] ?? 0,
                'function' => $entry['function'],
            ];
        }

        return $frames;
    }
}
