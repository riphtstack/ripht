<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * CONFIRM — a yes/no prompt. Under `ripht run`:
 *
 *   $ok = new Confirm($console, 'proceed with install?', default: true)->run($ctx);
 *
 * The reducer flips a boolean on arrow/y/n; the engine draws both options with the selected one accented
 * and the other muted. Here we draw one representative frame; live keys need the Ripht runtime.
 *
 * Run (from the package root):
 *   ripht run examples/confirm.php
 *   bin/ripht run examples/confirm.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\Confirm;

/**
 * @return list<Element>
 */
function confirm_demo(): array
{
    return [new Confirm('proceed with install?', true)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(confirm_demo());
}
