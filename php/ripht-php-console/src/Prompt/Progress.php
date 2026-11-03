<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Render\Progress as ProgressElement;
use Ripht\Contract\Context;

/**
 * A determinate progress bar around a piece of work — not a prompt. Unlike {@see Spinner} it is not
 * clock-animated: it redraws only when the work reports a new ratio, so there is no timer at all. The
 * work is handed a `report(float $ratio)` callback and calls it as it advances; the engine draws the
 * bar. Returns the work's value; clears the bar on exit.
 *
 * A report is a render, and a render is only queued; the work may never yield. So a report also
 * flushes, at most once per {@see self::FLUSH_INTERVAL_NS}: often enough for the bar to move, rarely
 * enough that a thousand reports a second cost a handful of writes.
 */
final class Progress
{
    /** The least time between two flushes of reported progress, in nanoseconds (about 20 per second). */
    private const int FLUSH_INTERVAL_NS = 50_000_000;

    public function __construct(private readonly Console $console)
    {
    }

    /**
     * Run `$work`, giving it a `report` callback to update the bar; returns the work's value.
     *
     * @template T
     *
     * @param callable(Context, callable(float): void): T $work
     *
     * @return T
     */
    public function run(Context $ctx, string $message, callable $work): mixed
    {
        $flushed = null;
        $report = function (float $ratio) use ($message, &$flushed): void {
            $this->console->render(new ProgressElement($message, $ratio));
            $now = hrtime(true);
            if ($flushed === null || $now - $flushed >= self::FLUSH_INTERVAL_NS) {
                $this->console->flush();
                $flushed = $now;
            }
        };
        try {
            $report(0.0);
            $result = $work($ctx, $report);
        } catch (\Throwable $fault) {
            try {
                $this->cleanup();
            } catch (\Throwable) {
            }

            throw $fault;
        }
        $this->cleanup();

        return $result;
    }

    private function cleanup(): void
    {
        $fault = null;
        try {
            $this->console->clear();
        } catch (\Throwable $caught) {
            $fault = $caught;
        }
        try {
            $this->console->flush();
        } catch (\Throwable $caught) {
            $fault ??= $caught;
        }
        if ($fault !== null) {
            throw $fault;
        }
    }
}
