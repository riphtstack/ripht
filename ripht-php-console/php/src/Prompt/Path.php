<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Prompt;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\PathField;
use Ripht\Contract\Context;

/**
 * A filesystem-path prompt: an input field that shows completion suggestions beneath it. Returns the
 * entered path.
 *
 * The text editing is {@see Input}'s pure reducer (reused, already tested); the one Path-specific piece
 * is the completer — a `callable(string $prefix): list<string>` that turns the current value into
 * suggestions. It is INJECTED (default: a filesystem glob), which keeps completion out of the reducer
 * (it's I/O) and makes the prompt testable with a stub completer.
 *
 * @implements Prompt<string>
 */
final class Path implements Prompt
{
    /** @var \Closure(string): list<string> */
    private readonly \Closure $completer;

    /** Max suggestions shown at once. */
    private const int MAX_COMPLETIONS = 8;

    /** @param callable(string): list<string> $completer */
    public function __construct(
        private readonly Console $console,
        private readonly string $label,
        callable $completer,
    ) {
        $this->completer = $completer(...);
    }

    /** @param (callable(string): list<string>)|null $completer */
    public static function fromEnv(mixed $carried, string $label, ?callable $completer = null): self
    {
        if (!$carried instanceof Console) {
            throw ConsoleFault::noConsole();
        }

        return new self($carried, $label, $completer ?? self::filesystem());
    }

    public function run(Context $ctx): string
    {
        $this->console->enterRaw();

        try {
            $events = $this->console->events($ctx);
            $state = InputState::initial();

            while (true) {
                $this->console->render($this->view($state));
                // Text editing reuses Input's reducer — Path only differs in what it shows.
                $state = Input::reduce($state, $events->receive());

                if ($state->submitted) {
                    return $state->value;
                }
                if ($state->aborted) {
                    $ctx->cancel();
                }
            }
        } finally {
            $this->console->leaveRaw();
        }
    }

    private function view(InputState $state): Element
    {
        $completions = array_slice(($this->completer)($state->value), 0, self::MAX_COMPLETIONS);

        return new PathField($this->label, $state->value, $state->cursor, $completions);
    }

    /**
     * The default completer: filesystem entries beginning with the current value, directories marked
     * with a trailing slash.
     *
     * @return callable(string): list<string>
     */
    private static function filesystem(): callable
    {
        return static function (string $prefix): array {
            if ($prefix === '') {
                return [];
            }
            $matches = glob($prefix . '*', GLOB_MARK);

            return $matches === false ? [] : $matches;
        };
    }
}
