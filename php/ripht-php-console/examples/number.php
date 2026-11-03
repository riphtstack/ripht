<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * NUMBER — a bounded number stepper. Under `ripht run`:
 *
 *   $workers = new Number($console, 'workers', min: 1.0, max: 16.0, step: 1.0)->run($ctx);
 *
 * The reducer owns the value text and stepping/validation against the bounds; the engine draws the
 * label, the value, and a muted bounds hint. Here we draw one representative frame. Live stepping
 * needs the Ripht runtime.
 *
 * Run (from the package root):
 *   ripht run examples/number.php
 *   bin/ripht run examples/number.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\NumberField;

/**
 * @return list<Element>
 */
function number_demo(): array
{
    return [new NumberField('workers', '4', 1.0, 16.0, 1.0)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(number_demo());
}
