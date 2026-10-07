<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Prompt;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Render\NumberField;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;

/**
 * A number prompt with optional bounds and a step. Typing edits the value; Up/Down step it (clamped to
 * the bounds); Enter returns a finite value within those bounds. The value lives as text so editing
 * is exact; only `run()` parses it at submit.
 *
 * @implements Prompt<float>
 */
final class Number implements Prompt
{
    private readonly float $default;

    public function __construct(
        private readonly Console $console,
        private readonly string $label,
        private readonly ?float $min = null,
        private readonly ?float $max = null,
        private readonly float $step = 1.0,
        ?float $default = null,
    ) {
        if ($min !== null && !is_finite($min)) {
            throw InvalidArgument::value('min', 'must be finite');
        }
        if ($max !== null && !is_finite($max)) {
            throw InvalidArgument::value('max', 'must be finite');
        }
        if ($min !== null && $max !== null && $min > $max) {
            throw InvalidArgument::value('min', 'must not exceed max');
        }
        if (!is_finite($step) || $step <= 0.0) {
            throw InvalidArgument::value('step', 'must be finite and greater than zero');
        }
        $resolved = $default ?? self::clamp(0.0, $min, $max);
        if (!is_finite($resolved)) {
            throw InvalidArgument::value('default', 'must be finite');
        }
        if (($min !== null && $resolved < $min) || ($max !== null && $resolved > $max)) {
            throw InvalidArgument::value('default', 'must be within min and max');
        }

        $this->default = $resolved;
    }

    /** The pure reducer. Bounds/step drive stepping + clamping; no I/O. */
    public static function reduce(
        NumberState $state,
        TerminalEvent $event,
        ?float $min,
        ?float $max,
        float $step,
    ): NumberState {
        if (!$event instanceof KeyEvent) {
            return $state;
        }
        if ($event->ctrl && $event->char === 'c') {
            return new NumberState($state->value, aborted: true);
        }

        return match (true) {
            $event->code === KeyCode::Enter && self::complete($state->value, $min, $max) => new NumberState($state->value, submitted: true),
            $event->code === KeyCode::Up && self::complete($state->value, $min, $max) => self::step($state, $step, $min, $max),
            $event->code === KeyCode::Down && self::complete($state->value, $min, $max) => self::step($state, -$step, $min, $max),
            $event->code === KeyCode::Backspace => new NumberState(self::dropLast($state->value)),
            $event->code === null && $event->char !== null && self::prefix($state->value . $event->char)
                => new NumberState($state->value . $event->char),
            default => $state,
        };
    }

    public function run(Context $ctx): float
    {
        $events = $this->console->events($ctx);
        $state = new NumberState(self::format($this->default));

        while (true) {
            $this->console->render($this->view($state));
            $state = self::reduce($state, $events->receive(), $this->min, $this->max, $this->step);

            if ($state->submitted) {
                return (float) $state->value;
            }
            if ($state->aborted) {
                $ctx->interrupt();
            }
        }
    }

    private static function prefix(string $value): bool
    {
        return preg_match('/^[+-]?(?:(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d*)?|\.)?$/D', $value) === 1;
    }

    private static function complete(string $value, ?float $min, ?float $max): bool
    {
        if (preg_match('/^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?$/D', $value) !== 1) {
            return false;
        }

        $number = (float) $value;

        return is_finite($number)
            && ($min === null || $number >= $min)
            && ($max === null || $number <= $max);
    }

    private static function step(
        NumberState $state,
        float $step,
        ?float $min,
        ?float $max,
    ): NumberState {
        $value = (float) $state->value + $step;
        if (!is_finite($value)) {
            $bound = $step > 0.0 ? $max : $min;

            return $bound === null ? $state : new NumberState(self::format($bound));
        }

        return new NumberState(self::format(self::clamp($value, $min, $max)));
    }

    private static function clamp(float $value, ?float $min, ?float $max): float
    {
        if ($min !== null && $value < $min) {
            $value = $min;
        }
        if ($max !== null && $value > $max) {
            $value = $max;
        }

        return $value;
    }

    private static function format(float $value): string
    {
        return (string) $value;
    }

    private static function dropLast(string $value): string
    {
        return mb_substr($value, 0, -1, 'UTF-8');
    }

    private function view(NumberState $state): Element
    {
        return new NumberField($this->label, $state->value, $this->min, $this->max, $this->step);
    }
}
