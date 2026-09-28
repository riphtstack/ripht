<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * NUMBER — a bounded number stepper, non-Consumer. In a real app (Phase 5):
 *
 *   $workers = Number::fromEnv($ctx->carried(), 'workers', min: 1.0, max: 16.0, step: 1.0)->run($ctx);
 *
 * The reducer owns the value text and stepping/validation against the bounds; the engine draws the
 * label, the value, and a muted bounds hint. Here we draw one representative frame. Live stepping
 * arrives at Phase 5.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/number.php
 *   composer -d php run example:number
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\NumberField;

/**
 * @return list<Element>
 */
function number_demo(): array
{
    return [new NumberField('workers', '4', 1.0, 16.0, 1.0)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(number_demo());
}
