<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * INPUT — a single-line text prompt. Under `ripht run` this is one call:
 *
 *   $name = new Input($console, 'project name')->run($ctx);
 *
 * The component is a pure reducer + a `view()` that packs state into an {@see InputField} render-intent;
 * the engine owns the prompt marker, the cursor glyph, and its placement. Here we draw one
 * representative frame of that widget through the engine. Live keystrokes need the Ripht runtime,
 * whose console session feeds terminal events to the reducer.
 *
 * Run (from the package root):
 *   ripht run examples/input.php
 *   bin/ripht run examples/input.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\InputField;

/**
 * @return list<Element>
 */
function input_demo(): array
{
    return [new InputField('project name', 'grace', 5, false)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(input_demo());
}
