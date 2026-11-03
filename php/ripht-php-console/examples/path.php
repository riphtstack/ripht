<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * PATH — a path prompt with filesystem completions. Under `ripht run`:
 *
 *   $dir = new Path($console, 'project directory', $completer)->run($ctx);
 *
 * A text field plus completion suggestions the reducer computed (the `$completer` maps a partial path to
 * candidates); the engine draws the field, the cursor, and the muted completions beneath it. Here we
 * draw one representative frame. Live completion needs the Ripht runtime.
 *
 * Run (from the package root):
 *   ripht run examples/path.php
 *   bin/ripht run examples/path.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\PathField;

/**
 * @return list<Element>
 */
function path_demo(): array
{
    return [new PathField('project directory', 'src/', 4, ['src/Contract/', 'src/Render/', 'src/Prompt/'])];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(path_demo());
}
