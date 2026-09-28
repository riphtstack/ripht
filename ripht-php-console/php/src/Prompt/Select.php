<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Prompt;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\ChoiceList;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;

/**
 * A single-choice prompt with type-to-filter. Shows labels, returns the chosen value `T`.
 *
 * The reducer is pure and takes the choice labels so filtering + active-row clamping are testable
 * without a terminal; the view packs the filtered labels + active index into a {@see ChoiceList}
 * render-intent; run wires them to the {@see Console}. Arrow keys move within the filtered view; typing
 * narrows it and resets to the top; Enter returns the active choice's value; Ctrl-C aborts.
 *
 * @template T
 * @implements Prompt<T>
 */
final class Select implements Prompt
{
    /** @var list<Choice<T>> */
    private readonly array $choices;

    /** @param list<Choice<T>> $choices */
    public function __construct(
        private readonly Console $console,
        private readonly string $label,
        array $choices,
    ) {
        $this->choices = $choices;
    }

    /**
     * @param  list<Choice<T2>> $choices
     * @return self<T2>
     *
     * @template T2
     */
    public static function fromEnv(mixed $carried, string $label, array $choices): self
    {
        if (!$carried instanceof Console) {
            throw ConsoleFault::noConsole();
        }

        return new self($carried, $label, $choices);
    }

    /** @return T */
    public function run(Context $ctx): mixed
    {
        $this->console->enterRaw();

        try {
            $events = $this->console->events($ctx);
            $state = new SelectState();

            while (true) {
                $this->console->render($this->view($state));
                $state = self::reduce($state, $events->receive(), $this->labels());

                if ($state->submitted) {
                    $matches = Filtering::matches($this->labels(), $state->filter);
                    if (isset($matches[$state->active])) {
                        return $this->choices[$matches[$state->active]]->value;
                    }
                    // Enter with no match is a no-op — keep prompting.
                    $state = new SelectState($state->active, $state->filter);
                    continue;
                }
                if ($state->aborted) {
                    $ctx->cancel();
                }
            }
        } finally {
            $this->console->leaveRaw();
        }
    }

    private function view(SelectState $state): Element
    {
        $matches = Filtering::matches($this->labels(), $state->filter);
        $visible = array_map(fn (int $index): string => $this->choices[$index]->label, $matches);

        return new ChoiceList(
            $this->label,
            $visible,
            $state->active,
            $state->filter === '' ? null : $state->filter,
        );
    }

    /** @return list<string> */
    private function labels(): array
    {
        return array_map(static fn (Choice $choice): string => $choice->label, $this->choices);
    }

    /**
     * The pure reducer. `$labels` are all choice labels, so filtering + clamping happen here without a
     * terminal.
     *
     * @param list<string> $labels
     */
    public static function reduce(SelectState $state, TerminalEvent $event, array $labels): SelectState
    {
        if (!$event instanceof KeyEvent) {
            return $state;
        }
        if ($event->ctrl && $event->char === 'c') {
            return new SelectState($state->active, $state->filter, aborted: true);
        }

        $count = count(Filtering::matches($labels, $state->filter));

        return match (true) {
            $event->code === KeyCode::Enter => new SelectState($state->active, $state->filter, submitted: true),
            $event->code === KeyCode::Up => new SelectState(max(0, $state->active - 1), $state->filter),
            $event->code === KeyCode::Down => new SelectState(min(max(0, $count - 1), $state->active + 1), $state->filter),
            $event->code === KeyCode::Backspace => new SelectState(0, self::dropLast($state->filter)),
            $event->code === null && $event->char !== null => new SelectState(0, $state->filter . $event->char),
            default => $state,
        };
    }

    private static function dropLast(string $filter): string
    {
        $chars = mb_str_split($filter);
        array_pop($chars);

        return implode('', $chars);
    }
}
