<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Native\ConsoleFault;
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
    public function __construct(private readonly Console $console) {}

    public static function fromEnv(mixed $carried): self
    {
        if (!$carried instanceof Console) {
            throw ConsoleFault::noConsole();
        }

        return new self($carried);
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
        $this->console->render(new SpinnerElement($message));
        $this->console->flush();

        try {
            return $work($ctx);
        } finally {
            $this->console->clear();
        }
    }
}
