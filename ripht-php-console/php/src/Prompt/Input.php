<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Prompt;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\InputField;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Console\Terminal\PasteEvent;
use Ripht\Contract\Context;

/**
 * A single-line text prompt. `mask` makes it a password field. Returns the entered string.
 *
 * The component is split so the interaction is testable without a terminal: {@see Input::reduce()} is a
 * pure `(state, event) -> state` function (feed it synthetic {@see TerminalEvent}s and assert the
 * state), {@see Input::view()} packs the state into a reified {@see InputField} render-intent (no render
 * logic — the engine draws it), and {@see Input::run()} is the thin loop that wires them to the
 * {@see Console} capability: render, park on the next event (kernel-woken), reduce, repeat.
 *
 * @implements Prompt<string>
 */
final class Input implements Prompt
{
    public function __construct(
        private readonly Console $console,
        private readonly string $label,
        private readonly bool $mask = false,
    ) {}

    /**
     * Resolve the terminal capability from the scope's carried value (§6) and build the prompt.
     * Refuses (as a fault) when no `Console` was carried — a dispatch-site mistake, surfaced loudly.
     */
    public static function fromEnv(mixed $carried, string $label, bool $mask = false): self
    {
        if (!$carried instanceof Console) {
            throw ConsoleFault::noConsole();
        }

        return new self($carried, $label, $mask);
    }

    public function run(Context $ctx): string
    {
        $this->console->enterRaw();

        try {
            $events = $this->console->events($ctx);
            $state = InputState::initial();

            while (true) {
                $this->console->render($this->view($state));
                // Parks kernel-woken; a parent cancel or Ctrl-C-as-cancel unwinds this as a CancelSignal.
                $state = self::reduce($state, $events->receive());

                if ($state->submitted) {
                    return $state->value;
                }
                if ($state->aborted) {
                    // Ctrl-C in raw mode is a byte, not a signal (§8) — translate it to one cancellation
                    // model. The cancel releases the next park as a CancelSignal → observed as Cancelled.
                    $ctx->cancel();
                }
            }
        } finally {
            // RAII: the terminal is restored on every exit — return, cancel, or fault (§8).
            $this->console->leaveRaw();
        }
    }

    /** Packs interaction state into a render-intent. No glyphs/layout here — the engine owns those. */
    private function view(InputState $state): Element
    {
        return new InputField($this->label, $state->value, $state->cursor, $this->mask);
    }

    /**
     * The pure reducer: one event, one new state. No I/O, no rendering — unit-testable in isolation.
     */
    public static function reduce(InputState $state, TerminalEvent $event): InputState
    {
        if ($event instanceof KeyEvent) {
            if ($event->ctrl && $event->char === 'c') {
                return new InputState($state->value, $state->cursor, aborted: true);
            }

            return match ($event->code) {
                KeyCode::Enter => new InputState($state->value, $state->cursor, submitted: true),
                KeyCode::Backspace => self::deleteBefore($state),
                KeyCode::Delete => self::deleteAt($state),
                KeyCode::Left => new InputState($state->value, max(0, $state->cursor - 1)),
                KeyCode::Right => new InputState($state->value, min(self::length($state->value), $state->cursor + 1)),
                KeyCode::Home => new InputState($state->value, 0),
                KeyCode::End => new InputState($state->value, self::length($state->value)),
                null => $event->char !== null ? self::insert($state, $event->char) : $state,
                default => $state,
            };
        }

        if ($event instanceof PasteEvent) {
            return self::insert($state, $event->text);
        }

        return $state;
    }

    private static function length(string $value): int
    {
        return mb_strlen($value);
    }

    private static function insert(InputState $state, string $text): InputState
    {
        $chars = mb_str_split($state->value);
        array_splice($chars, $state->cursor, 0, mb_str_split($text));

        return new InputState(implode('', $chars), $state->cursor + mb_strlen($text));
    }

    private static function deleteBefore(InputState $state): InputState
    {
        if ($state->cursor === 0) {
            return $state;
        }
        $chars = mb_str_split($state->value);
        array_splice($chars, $state->cursor - 1, 1);

        return new InputState(implode('', $chars), $state->cursor - 1);
    }

    private static function deleteAt(InputState $state): InputState
    {
        $chars = mb_str_split($state->value);
        if ($state->cursor >= count($chars)) {
            return $state;
        }
        array_splice($chars, $state->cursor, 1);

        return new InputState(implode('', $chars), $state->cursor);
    }
}
