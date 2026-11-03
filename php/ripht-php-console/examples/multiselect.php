<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * MULTISELECT — a multi-choice list with Space to toggle. Under `ripht run`:
 *
 *   $features = new MultiSelect($console, 'features', [
 *       new Choice('Authentication', 'auth'), new Choice('Caching', 'cache'),
 *       new Choice('Queues', 'queue'), new Choice('WebSockets', 'websockets'),
 *   ])->run($ctx);
 *
 * Like Select but each visible item carries a checkbox; the reducer owns the active index and which are
 * selected, the engine owns the checkbox glyphs and the highlight. Here we draw one representative frame
 * (auth + queue checked, queue active). Live toggling needs the Ripht runtime.
 *
 * Run (from the package root):
 *   ripht run examples/multiselect.php
 *   bin/ripht run examples/multiselect.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\MultiChoiceList;

/**
 * @return list<Element>
 */
function multiselect_demo(): array
{
    return [new MultiChoiceList('features', ['auth', 'cache', 'queue', 'websockets'], 2, [0, 2])];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(multiselect_demo());
}
