<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Progress as ProgressElement;
use Ripht\Contract\Context;

/**
 * A determinate progress bar around a piece of work — not a prompt. Unlike {@see Spinner} it is not
 * clock-animated: it redraws only when the work reports a new ratio, so there is no timer at all. The
 * work is handed a `report(float $ratio)` callback and calls it as it advances; the engine draws the
 * bar. Returns the work's value; clears the bar on exit.
 */
final class Progress
{
    public function __construct(private readonly Console $console) {}

    public static function fromEnv(mixed $carried): self
    {
        if (!$carried instanceof Console) {
            throw ConsoleFault::noConsole();
        }

        return new self($carried);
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
        $report = function (float $ratio) use ($message): void {
            $this->console->render(new ProgressElement($message, $ratio));
        };
        $report(0.0);

        try {
            return $work($ctx, $report);
        } finally {
            $this->console->clear();
        }
    }
}
