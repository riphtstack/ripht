<?php

declare(strict_types=1);

/**
 * PROMPT REDUCERS — the pure state machines for Confirm and Select, replayed with synthetic events.
 *
 * Run: ~/.ripht/php/bin/php php/tests/prompt_reducers.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Prompt\Confirm;
use Ripht\Console\Prompt\ConfirmState;
use Ripht\Console\Prompt\Filtering;
use Ripht\Console\Prompt\Select;
use Ripht\Console\Prompt\SelectState;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;

/** @var list<string> $failures */
$failures = [];
$check = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

// --- Confirm -------------------------------------------------------------
$yes = Confirm::reduce(new ConfirmState(false), new KeyEvent(null, 'y'));
$check($yes->value === true, 'Confirm: y sets true');
$no = Confirm::reduce(new ConfirmState(true), new KeyEvent(null, 'n'));
$check($no->value === false, 'Confirm: n sets false');
$toggled = Confirm::reduce(new ConfirmState(false), new KeyEvent(KeyCode::Left, null));
$check($toggled->value === true, 'Confirm: Left toggles');
$submit = Confirm::reduce(new ConfirmState(true), new KeyEvent(KeyCode::Enter, null));
$check($submit->submitted && $submit->value === true, 'Confirm: Enter submits current');
$abort = Confirm::reduce(new ConfirmState(false), new KeyEvent(null, 'c', ctrl: true));
$check($abort->aborted, 'Confirm: Ctrl-C aborts');

// --- Select --------------------------------------------------------------
$labels = ['red', 'green', 'blue'];
$down = Select::reduce(new SelectState(), new KeyEvent(KeyCode::Down, null), $labels);
$check($down->active === 1, 'Select: Down moves active down');
$clamped = Select::reduce(new SelectState(2), new KeyEvent(KeyCode::Down, null), $labels);
$check($clamped->active === 2, 'Select: Down clamps at the last match');
$top = Select::reduce(new SelectState(0), new KeyEvent(KeyCode::Up, null), $labels);
$check($top->active === 0, 'Select: Up at the top stays');

$typed = Select::reduce(new SelectState(1), new KeyEvent(null, 'g'), $labels);
$check($typed->filter === 'g' && $typed->active === 0, 'Select: typing narrows the filter and resets to top');
$check(Filtering::matches($labels, 'g') === [1], 'Select: filter matches only green');

// with a one-match filter, Down cannot move past 0
$oneMatch = Select::reduce(new SelectState(0, 'g'), new KeyEvent(KeyCode::Down, null), $labels);
$check($oneMatch->active === 0, 'Select: Down clamps to the single filtered match');

$backspace = Select::reduce(new SelectState(0, 'gr'), new KeyEvent(KeyCode::Backspace, null), $labels);
$check($backspace->filter === 'g', 'Select: Backspace drops the last filter char');

$selectSubmit = Select::reduce(new SelectState(1), new KeyEvent(KeyCode::Enter, null), $labels);
$check($selectSubmit->submitted, 'Select: Enter submits');
$selectAbort = Select::reduce(new SelectState(), new KeyEvent(null, 'c', ctrl: true), $labels);
$check($selectAbort->aborted, 'Select: Ctrl-C aborts');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
