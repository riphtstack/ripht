<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * SPINNER — a spinner animating while background work runs, non-Consumer. In a real app (Phase 5):
 *
 *   $result = Spinner::fromEnv($ctx->carried())->run($ctx, 'building the runtime store',
 *       static fn (Context $c): string => build_the_store($c));
 *
 * The caller supplies reified state — a message and a `frame` number bumped on a frame clock; the engine
 * owns the braille frame set and its ASCII fallback, rendering `frames[frame % len]`. The animation runs
 * on a fiber under the work's scope, so finishing the work cancels the frame loop.
 *
 * Here we draw one representative frame. To watch it animate IN PLACE right now (the engine owns the
 * redraw), run the Rust `gallery` example from the
 * Ripht repository root: `cargo run -p ripht-console --example gallery`.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/spinner.php
 *   composer -d php run example:spinner
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\Spinner;

/**
 * @return list<Element>
 */
function spinner_demo(): array
{
    // Frame 7 of the engine's braille set — the number is all PHP supplies; the glyph is the engine's.
    return [new Spinner('building the runtime store', 7)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(spinner_demo());
}
