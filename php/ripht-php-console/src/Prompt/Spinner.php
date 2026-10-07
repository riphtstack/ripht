<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Render\Spinner as SpinnerElement;
use Ripht\Contract\Context;

/**
 * A spinner shown WHILE a piece of work runs — not a prompt (it returns the work's result, not a user
 * choice). It renders once: the engine owns the animation clock, so the spinner keeps turning while the
 * work holds the CPU, and PHP spends nothing on it until the work settles and the line is cleared.
 *
 * The spinner means "the session is alive", not "PHP is making progress": the engine turns it on its
 * own thread whatever PHP is doing.
 */
final class Spinner
{
    public function __construct(private readonly Console $console)
    {
    }

    /**
     * Run `$work` while spinning `$message`; returns the work's value. The spinner stops (and the line
     * clears) on every exit — return, cancel, or fault.
     *
     * @template T
     *
     * @param callable(Context): T $work
     *
     * @return T
     */
    public function run(Context $ctx, string $message, callable $work): mixed
    {
        try {
            $this->console->render(new SpinnerElement($message));
            $this->console->flush();
            $result = $work($ctx);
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
