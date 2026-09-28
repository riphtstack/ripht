<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Prompt;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Confirm as ConfirmElement;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;

/**
 * A yes/no prompt. Returns a bool. `y`/`n` set the choice, Left/Right/Tab toggle it, Enter submits,
 * Ctrl-C aborts. Same reducer/view/run split as {@see Input}.
 *
 * @implements Prompt<bool>
 */
final class Confirm implements Prompt
{
    public function __construct(
        private readonly Console $console,
        private readonly string $label,
        private readonly bool $default = false,
    ) {}

    public static function fromEnv(mixed $carried, string $label, bool $default = false): self
    {
        if (!$carried instanceof Console) {
            throw ConsoleFault::noConsole();
        }

        return new self($carried, $label, $default);
    }

    public function run(Context $ctx): bool
    {
        $this->console->enterRaw();

        try {
            $events = $this->console->events($ctx);
            $state = new ConfirmState($this->default);

            while (true) {
                $this->console->render($this->view($state));
                $state = self::reduce($state, $events->receive());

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

    private function view(ConfirmState $state): Element
    {
        return new ConfirmElement($this->label, $state->value);
    }

    /** The pure reducer: one event, one new state. */
    public static function reduce(ConfirmState $state, TerminalEvent $event): ConfirmState
    {
        if (!$event instanceof KeyEvent) {
            return $state;
        }
        if ($event->ctrl && $event->char === 'c') {
            return new ConfirmState($state->value, aborted: true);
        }

        return match (true) {
            $event->code === KeyCode::Enter => new ConfirmState($state->value, submitted: true),
            $event->char === 'y' || $event->char === 'Y' => new ConfirmState(true),
            $event->char === 'n' || $event->char === 'N' => new ConfirmState(false),
            $event->code === KeyCode::Left || $event->code === KeyCode::Right || $event->code === KeyCode::Tab
                => new ConfirmState(!$state->value),
            default => $state,
        };
    }
}
