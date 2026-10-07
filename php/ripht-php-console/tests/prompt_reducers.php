<?php

declare(strict_types=1);

/*
 * PROMPT REDUCERS — the pure state machines for Confirm and Select, replayed with synthetic events.
 *
 * Run from the package root with `composer run test:reducers`.
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Prompt\Confirm;
use Ripht\Console\Prompt\ConfirmState;
use Ripht\Console\Prompt\Filtering;
use Ripht\Console\Prompt\MultiSelect;
use Ripht\Console\Prompt\MultiSelectState;
use Ripht\Console\Prompt\Number;
use Ripht\Console\Prompt\NumberState;
use Ripht\Console\Prompt\Select;
use Ripht\Console\Prompt\SelectState;
use Ripht\Console\Prompt\Tree;
use Ripht\Console\Prompt\TreeState;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;

/** @var list<string> $failures */
$failures = [];
$check = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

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

$oneMatch = Select::reduce(new SelectState(0, 'g'), new KeyEvent(KeyCode::Down, null), $labels);
$check($oneMatch->active === 0, 'Select: Down clamps to the single filtered match');

$backspace = Select::reduce(new SelectState(0, 'gr'), new KeyEvent(KeyCode::Backspace, null), $labels);
$check($backspace->filter === 'g', 'Select: Backspace drops the last filter char');

$selectSubmit = Select::reduce(new SelectState(1), new KeyEvent(KeyCode::Enter, null), $labels);
$check($selectSubmit->submitted, 'Select: Enter submits');
$selectAbort = Select::reduce(new SelectState(), new KeyEvent(null, 'c', ctrl: true), $labels);
$check($selectAbort->aborted, 'Select: Ctrl-C aborts');

$toggleOn = MultiSelect::reduce(new MultiSelectState(), new KeyEvent(null, ' '), $labels);
$check($toggleOn->selected === [0], 'MultiSelect: Space checks the active row (original index)');
$toggleOff = MultiSelect::reduce($toggleOn, new KeyEvent(null, ' '), $labels);
$check($toggleOff->selected === [], 'MultiSelect: Space again unchecks it');
$downThenToggle = MultiSelect::reduce(
    MultiSelect::reduce(new MultiSelectState(), new KeyEvent(KeyCode::Down, null), $labels),
    new KeyEvent(null, ' '),
    $labels,
);
$check($downThenToggle->selected === [1], 'MultiSelect: selection tracks the original index');
$filtered = MultiSelect::reduce(new MultiSelectState(0, 'g'), new KeyEvent(null, ' '), $labels);
$check($filtered->selected === [1], 'MultiSelect: Space under a filter checks the original index');
$msSubmit = MultiSelect::reduce(new MultiSelectState(0, '', [0, 2]), new KeyEvent(KeyCode::Enter, null), $labels);
$check($msSubmit->submitted && $msSubmit->selected === [0, 2], 'MultiSelect: Enter submits with selections intact');

$typed5 = Number::reduce(new NumberState(''), new KeyEvent(null, '5'), null, null, 1.0);
$check($typed5->value === '5', 'Number: typing a digit appends');
$stepUp = Number::reduce(new NumberState('5'), new KeyEvent(KeyCode::Up, null), null, null, 1.0);
$check($stepUp->value === '6', 'Number: Up steps by the step');
$stepDown = Number::reduce(new NumberState('5'), new KeyEvent(KeyCode::Down, null), null, null, 1.0);
$check($stepDown->value === '4', 'Number: Down steps down');
$clampedUp = Number::reduce(new NumberState('5'), new KeyEvent(KeyCode::Up, null), null, 5.0, 1.0);
$check($clampedUp->value === '5', 'Number: Up clamps at max');
$numBack = Number::reduce(new NumberState('12'), new KeyEvent(KeyCode::Backspace, null), null, null, 1.0);
$check($numBack->value === '1', 'Number: Backspace drops the last char');
$nonNumeric = Number::reduce(new NumberState('1'), new KeyEvent(null, 'a'), null, null, 1.0);
$check($nonNumeric->value === '1', 'Number: a non-numeric char is ignored');
$numAbort = Number::reduce(new NumberState('1'), new KeyEvent(null, 'c', ctrl: true), null, null, 1.0);
$check($numAbort->aborted, 'Number: Ctrl-C aborts');
$scientific = new NumberState('');
foreach (['-', '1', '.', '2', 'e', '-', '3'] as $char) {
    $scientific = Number::reduce($scientific, new KeyEvent(null, $char), null, null, 1.0);
}
$check($scientific->value === '-1.2e-3', 'Number: scientific notation remains editable through valid prefixes');
$incomplete = Number::reduce(new NumberState('1e-'), new KeyEvent(KeyCode::Enter, null), null, null, 1.0);
$check(!$incomplete->submitted, 'Number: Enter does not submit an incomplete exponent');
$unstepped = Number::reduce(new NumberState('1e+'), new KeyEvent(KeyCode::Up, null), null, null, 1.0);
$check($unstepped->value === '1e+', 'Number: stepping an incomplete value is a no-op');
$completed = Number::reduce(new NumberState('1e2'), new KeyEvent(KeyCode::Enter, null), null, null, 1.0);
$check($completed->submitted, 'Number: Enter submits complete scientific notation');
$aboveMaximum = Number::reduce(new NumberState('1e2'), new KeyEvent(KeyCode::Enter, null), null, 10.0, 1.0);
$check(!$aboveMaximum->submitted, 'Number: Enter refuses scientific notation above max');
$belowMinimum = Number::reduce(new NumberState('-1e2'), new KeyEvent(KeyCode::Enter, null), -10.0, null, 1.0);
$check(!$belowMinimum->submitted, 'Number: Enter refuses scientific notation below min');
$outsideStep = Number::reduce(new NumberState('100'), new KeyEvent(KeyCode::Down, null), 0.0, 10.0, 1.0);
$check($outsideStep->value === '100', 'Number: stepping an out-of-range value is a no-op');
$overflowUp = Number::reduce(new NumberState('1e308'), new KeyEvent(KeyCode::Up, null), null, null, 1e308);
$check($overflowUp->value === '1e308', 'Number: Up leaves an unbounded value unchanged when the sum overflows');
$overflowDown = Number::reduce(new NumberState('-1e308'), new KeyEvent(KeyCode::Down, null), null, null, 1e308);
$check($overflowDown->value === '-1e308', 'Number: Down leaves an unbounded value unchanged when the difference overflows');
$positiveBound = 1.5e308;
$boundedOverflowUp = Number::reduce(new NumberState('1e308'), new KeyEvent(KeyCode::Up, null), null, $positiveBound, 1e308);
$check($boundedOverflowUp->value === (string) $positiveBound, 'Number: Up clamps an overflowing sum to a finite maximum');
$negativeBound = -1.5e308;
$boundedOverflowDown = Number::reduce(new NumberState('-1e308'), new KeyEvent(KeyCode::Down, null), $negativeBound, null, 1e308);
$check($boundedOverflowDown->value === (string) $negativeBound, 'Number: Down clamps an overflowing difference to a finite minimum');

$treeRows = [['id' => '0', 'expandable' => true], ['id' => '1', 'expandable' => false]];
$treeDown = Tree::reduce(new TreeState(), new KeyEvent(KeyCode::Down, null), $treeRows);
$check($treeDown->cursor === 1, 'Tree: Down moves the cursor');
$treeExpand = Tree::reduce(new TreeState(0), new KeyEvent(KeyCode::Right, null), $treeRows);
$check($treeExpand->expanded === ['0'], 'Tree: Right expands the active branch');
$treeCollapse = Tree::reduce(new TreeState(0, ['0']), new KeyEvent(KeyCode::Left, null), $treeRows);
$check($treeCollapse->expanded === [], 'Tree: Left collapses the active branch');
$treeLeaf = Tree::reduce(new TreeState(1), new KeyEvent(KeyCode::Right, null), $treeRows);
$check($treeLeaf->expanded === [], 'Tree: Right on a leaf is a no-op');
$treeSpace = Tree::reduce(new TreeState(0), new KeyEvent(null, ' '), $treeRows);
$check($treeSpace->expanded === ['0'], 'Tree: Space also expands');
$treeSubmit = Tree::reduce(new TreeState(0), new KeyEvent(KeyCode::Enter, null), $treeRows);
$check($treeSubmit->submitted, 'Tree: Enter submits');
$treeAbort = Tree::reduce(new TreeState(), new KeyEvent(null, 'c', ctrl: true), $treeRows);
$check($treeAbort->aborted, 'Tree: Ctrl-C aborts');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
