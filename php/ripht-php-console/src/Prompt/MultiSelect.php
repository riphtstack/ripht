<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Prompt;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Render\MultiChoiceList;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Console\Validation;
use Ripht\Contract\Context;

/**
 * A multi-choice prompt with type-to-filter. Space toggles the active row; Enter returns the selected
 * values as a `list<T>` (in original order). Selections are tracked by ORIGINAL index, so filtering
 * hides but never clears them.
 *
 * @template T
 * @implements Prompt<list<T>>
 */
final class MultiSelect implements Prompt
{
    /** @var list<Choice<T>> */
    private readonly array $choices;

    /** @param list<Choice<T>> $choices */
    public function __construct(
        private readonly Console $console,
        private readonly string $label,
        array $choices,
    ) {
        $this->choices = Validation::instances('choices', $choices, Choice::class, false);
    }

    /**
     * The pure reducer. `$labels` are all choice labels, so filtering, clamping, and mapping the active
     * row to its original index (for Space) all happen here without a terminal.
     *
     * @param list<string> $labels
     */
    public static function reduce(MultiSelectState $state, TerminalEvent $event, array $labels): MultiSelectState
    {
        if (!$event instanceof KeyEvent) {
            return $state;
        }
        if ($event->ctrl && $event->char === 'c') {
            return new MultiSelectState($state->active, $state->filter, $state->selected, aborted: true);
        }

        $matches = Filtering::matches($labels, $state->filter);
        $count = count($matches);

        return match (true) {
            $event->code === KeyCode::Enter => new MultiSelectState($state->active, $state->filter, $state->selected, submitted: true),
            $event->code === KeyCode::Up => new MultiSelectState(max(0, $state->active - 1), $state->filter, $state->selected),
            $event->code === KeyCode::Down => new MultiSelectState(min(max(0, $count - 1), $state->active + 1), $state->filter, $state->selected),
            $event->char === ' ' => self::toggle($state, $matches),
            $event->code === KeyCode::Backspace => new MultiSelectState(0, self::dropLast($state->filter), $state->selected),
            $event->code === null && $event->char !== null => new MultiSelectState(0, $state->filter . $event->char, $state->selected),
            default => $state,
        };
    }

    /** @return list<T> */
    public function run(Context $ctx): array
    {
        $events = $this->console->events($ctx);
        $state = new MultiSelectState();

        while (true) {
            $this->console->render($this->view($state));
            $state = self::reduce($state, $events->receive(), $this->labels());

            if ($state->submitted) {
                $chosen = [];
                foreach ($this->choices as $index => $choice) {
                    if (in_array($index, $state->selected, true)) {
                        $chosen[] = $choice->value;
                    }
                }

                return $chosen;
            }
            if ($state->aborted) {
                $ctx->interrupt();
            }
        }
    }

    /**
     * @param list<int> $matches filtered original indices
     */
    private static function toggle(MultiSelectState $state, array $matches): MultiSelectState
    {
        if (!isset($matches[$state->active])) {
            return $state;
        }
        $original = $matches[$state->active];
        $selected = $state->selected;
        $at = array_search($original, $selected, true);
        if ($at === false) {
            $selected[] = $original;
        } else {
            array_splice($selected, $at, 1);
        }
        sort($selected);

        return new MultiSelectState($state->active, $state->filter, $selected);
    }

    private static function dropLast(string $filter): string
    {
        $chars = mb_str_split($filter, 1, 'UTF-8');
        array_pop($chars);

        return implode('', $chars);
    }

    private function view(MultiSelectState $state): Element
    {
        $matches = Filtering::matches($this->labels(), $state->filter);
        $visible = [];
        $selectedVisible = [];
        foreach ($matches as $position => $original) {
            $visible[] = $this->choices[$original]->label;
            if (in_array($original, $state->selected, true)) {
                $selectedVisible[] = $position;
            }
        }

        return new MultiChoiceList($this->label, $visible, $state->active, $selectedVisible);
    }

    /** @return list<string> */
    private function labels(): array
    {
        return array_map(static fn (Choice $choice): string => $choice->label, $this->choices);
    }
}
