<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Prompt;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\NumberField;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;

/**
 * A number prompt with optional bounds and a step. Typing edits the value; Up/Down step it (clamped to
 * the bounds); Enter returns the parsed, clamped `float`. The value lives as text so editing is exact;
 * only `run()` parses it at submit.
 *
 * @implements Prompt<float>
 */
final class Number implements Prompt
{
    public function __construct(
        private readonly Console $console,
        private readonly string $label,
        private readonly ?float $min = null,
        private readonly ?float $max = null,
        private readonly float $step = 1.0,
        private readonly float $default = 0.0,
    ) {}

    public static function fromEnv(
        mixed $carried,
        string $label,
        ?float $min = null,
        ?float $max = null,
        float $step = 1.0,
        float $default = 0.0,
    ): self {
        if (!$carried instanceof Console) {
            throw ConsoleFault::noConsole();
        }

        return new self($carried, $label, $min, $max, $step, $default);
    }

    public function run(Context $ctx): float
    {
        $this->console->enterRaw();

        try {
            $events = $this->console->events($ctx);
            $state = new NumberState(self::format($this->default));

            while (true) {
                $this->console->render($this->view($state));
                $state = self::reduce($state, $events->receive(), $this->min, $this->max, $this->step);

                if ($state->submitted) {
                    return self::clamp((float) $state->value, $this->min, $this->max);
                }
                if ($state->aborted) {
                    $ctx->cancel();
                }
            }
        } finally {
            $this->console->leaveRaw();
        }
    }

    private function view(NumberState $state): Element
    {
        return new NumberField($this->label, $state->value, $this->min, $this->max, $this->step);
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
            $event->code === KeyCode::Enter => new NumberState($state->value, submitted: true),
            $event->code === KeyCode::Up => new NumberState(self::format(self::clamp((float) $state->value + $step, $min, $max))),
            $event->code === KeyCode::Down => new NumberState(self::format(self::clamp((float) $state->value - $step, $min, $max))),
            $event->code === KeyCode::Backspace => new NumberState(self::dropLast($state->value)),
            $event->code === null && $event->char !== null && self::isNumeric($event->char) => new NumberState($state->value . $event->char),
            default => $state,
        };
    }

    private static function isNumeric(string $char): bool
    {
        return $char === '-' || $char === '.' || ($char >= '0' && $char <= '9');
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
        // Drop a trailing ".0" so a whole number reads as "5", not "5.0".
        return (string) $value;
    }

    private static function dropLast(string $value): string
    {
        return mb_substr($value, 0, -1);
    }
}
