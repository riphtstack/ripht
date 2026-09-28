<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * MULTISELECT — a multi-choice list with Space to toggle, non-Consumer. In a real app (Phase 5):
 *
 *   $features = MultiSelect::fromEnv($ctx->carried(), 'features', [
 *       new Choice('Authentication', 'auth'), new Choice('Caching', 'cache'),
 *       new Choice('Queues', 'queue'), new Choice('WebSockets', 'websockets'),
 *   ])->run($ctx); // list<string>
 *
 * Like Select but each visible item carries a checkbox; the reducer owns the active index and which are
 * selected, the engine owns the checkbox glyphs and the highlight. Here we draw one representative frame
 * (auth + queue checked, queue active). Live toggling arrives at Phase 5.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/multiselect.php
 *   composer -d php run example:multiselect
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\MultiChoiceList;

/**
 * @return list<Element>
 */
function multiselect_demo(): array
{
    return [new MultiChoiceList('features', ['auth', 'cache', 'queue', 'websockets'], 2, [0, 2])];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(multiselect_demo());
}
