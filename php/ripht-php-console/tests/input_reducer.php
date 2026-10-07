<?php

declare(strict_types=1);

/*
 * INPUT REDUCER — the pure interaction state machine, verified with synthetic terminal events.
 *
 * No natives, no terminal: Input::reduce is a pure (state, event) -> state function, so the whole
 * keyboard behavior of the input prompt is checked by replaying events and asserting the state.
 * run()'s wiring to a live Console needs the Ripht runtime and is not exercised here.
 *
 * Run from the package root with `composer run test:reducers`.
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Prompt\Input;
use Ripht\Console\Prompt\InputState;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Console\Terminal\PasteEvent;

/** @var list<string> $failures */
$failures = [];
$check = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * @param list<\Ripht\Console\Contract\TerminalEvent> $events
 */
$replay = static function (InputState $state, array $events): InputState {
    foreach ($events as $event) {
        if (!$event instanceof TerminalEvent) {
            throw new \LogicException('input replay expects terminal events');
        }
        $state = Input::reduce($state, $event);
    }

    return $state;
};

$typed = $replay(InputState::initial(), [new KeyEvent(null, 'h'), new KeyEvent(null, 'i')]);
$check($typed->value === 'hi' && $typed->cursor === 2, 'typing inserts and advances the cursor');

$submitted = Input::reduce(InputState::initial('x'), new KeyEvent(KeyCode::Enter, null));
$check($submitted->submitted && !$submitted->aborted && $submitted->value === 'x', 'Enter submits');

$aborted = Input::reduce(InputState::initial(), new KeyEvent(null, 'c', ctrl: true));
$check($aborted->aborted && !$aborted->submitted, 'Ctrl-C aborts');

$back = $replay(InputState::initial('abc'), [new KeyEvent(KeyCode::Backspace, null)]);
$check($back->value === 'ab' && $back->cursor === 2, 'Backspace deletes before the cursor');

$mid = $replay(InputState::initial('ac'), [new KeyEvent(KeyCode::Left, null), new KeyEvent(null, 'b')]);
$check($mid->value === 'abc' && $mid->cursor === 2, 'Left then type inserts mid-string');

$home = $replay(InputState::initial('abc'), [new KeyEvent(KeyCode::Home, null)]);
$check($home->cursor === 0, 'Home moves to the start');
$end = Input::reduce($home, new KeyEvent(KeyCode::End, null));
$check($end->cursor === 3, 'End moves to the end');

$del = $replay(InputState::initial('abc'), [new KeyEvent(KeyCode::Home, null), new KeyEvent(KeyCode::Delete, null)]);
$check($del->value === 'bc' && $del->cursor === 0, 'Delete removes the char at the cursor');

$paste = $replay(InputState::initial(), [new PasteEvent('paste')]);
$check($paste->value === 'paste' && $paste->cursor === 5, 'Paste inserts a block and advances past it');

$multibyte = $replay(InputState::initial('caf'), [new KeyEvent(null, "\u{e9}")]);
$check($multibyte->value === "caf\u{e9}" && $multibyte->cursor === 4, 'a multi-byte code point advances the cursor by one');

$edge = Input::reduce(InputState::initial(), new KeyEvent(KeyCode::Backspace, null));
$check($edge->value === '' && $edge->cursor === 0, 'Backspace at the start is a no-op');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
