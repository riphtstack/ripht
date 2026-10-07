<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Prompt;
use Ripht\Console\Contract\TerminalEvent;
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
    ) {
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

    /**
     * Each turn parks kernel-woken on the next event; a parent cancel or a Ctrl-C unwinds the park as a
     * CancelSignal. Ctrl-C in raw mode is a key event, not a signal (§8), so an aborted state interrupts
     * the scope, as SIGINT would: the next park releases as a CancelSignal with cause `Interrupt`, and
     * one that leaves `Runtime::run` uncaught ends the process quietly with status 130.
     */
    public function run(Context $ctx): string
    {
        $events = $this->console->events($ctx);
        $state = InputState::initial();

        while (true) {
            $this->console->render($this->view($state));
            $state = self::reduce($state, $events->receive());

            if ($state->submitted) {
                return $state->value;
            }
            if ($state->aborted) {
                $ctx->interrupt();
            }
        }
    }

    private static function length(string $value): int
    {
        return mb_strlen($value, 'UTF-8');
    }

    private static function insert(InputState $state, string $text): InputState
    {
        $chars = mb_str_split($state->value, 1, 'UTF-8');
        array_splice($chars, $state->cursor, 0, mb_str_split($text, 1, 'UTF-8'));

        return new InputState(implode('', $chars), $state->cursor + mb_strlen($text, 'UTF-8'));
    }

    private static function deleteBefore(InputState $state): InputState
    {
        if ($state->cursor === 0) {
            return $state;
        }
        $chars = mb_str_split($state->value, 1, 'UTF-8');
        array_splice($chars, $state->cursor - 1, 1);

        return new InputState(implode('', $chars), $state->cursor - 1);
    }

    private static function deleteAt(InputState $state): InputState
    {
        $chars = mb_str_split($state->value, 1, 'UTF-8');
        if ($state->cursor >= count($chars)) {
            return $state;
        }
        array_splice($chars, $state->cursor, 1);

        return new InputState(implode('', $chars), $state->cursor);
    }

    /** Packs interaction state into a render-intent. No glyphs/layout here — the engine owns those. */
    private function view(InputState $state): Element
    {
        return new InputField($this->label, $state->value, $state->cursor, $this->mask);
    }
}
