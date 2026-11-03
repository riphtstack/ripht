<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Prompt;
use Ripht\Console\Render\PathField;
use Ripht\Console\Validation;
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
    /** Max suggestions shown at once. */
    private const int MAX_COMPLETIONS = 8;

    /** @var \Closure(string): list<string> */
    private readonly \Closure $completer;

    /** @param (callable(string): list<string>)|null $completer */
    public function __construct(
        private readonly Console $console,
        private readonly string $label,
        ?callable $completer = null,
    ) {
        $this->completer = ($completer ?? self::filesystem())(...);
    }

    /** Text editing reuses {@see Input::reduce()}; Path differs only in what it shows. */
    public function run(Context $ctx): string
    {
        $events = $this->console->events($ctx);
        $state = InputState::initial();

        while (true) {
            $this->console->render($this->view($state));
            $state = Input::reduce($state, $events->receive());

            if ($state->submitted) {
                return $state->value;
            }
            if ($state->aborted) {
                $ctx->interrupt();
            }
        }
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

    private function view(InputState $state): Element
    {
        $completions = array_slice(
            Validation::strings('completions', ($this->completer)($state->value)),
            0,
            self::MAX_COMPLETIONS,
        );

        return new PathField($this->label, $state->value, $state->cursor, $completions);
    }
}
