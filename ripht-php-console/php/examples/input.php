<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * INPUT — a single-line text prompt, non-Consumer. In a real app (Phase 5) this is one call:
 *
 *   $name = Input::fromEnv($ctx->carried(), 'project name')->run($ctx); // string
 *
 * The component is a pure reducer + a `view()` that packs state into an {@see InputField} render-intent;
 * the engine owns the prompt marker, the cursor glyph, and its placement. Here we draw one
 * representative frame of that widget through the engine. Live keystrokes arrive at Phase 5 (the
 * `ripht_term_*` event channel feeding the reducer).
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/input.php
 *   composer -d php run example:input
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\InputField;

/**
 * @return list<Element>
 */
function input_demo(): array
{
    // The frame Input::view() emits after typing "grace" with the cursor at the end.
    return [new InputField('project name', 'grace', 5, false)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(input_demo());
}
