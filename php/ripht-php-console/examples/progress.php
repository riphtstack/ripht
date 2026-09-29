<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * PROGRESS — a progress bar driven by a work callback, non-Consumer. In a real app (Phase 5):
 *
 *   $result = Progress::fromEnv($ctx->carried())->run($ctx, 'downloading dependencies',
 *       static function (Context $c, callable $report): int {
 *           foreach (steps() as $i => $step) { do_step($step); $report($i / $total); }
 *           return $total;
 *       });
 *
 * The caller supplies only the ratio (reified state); the engine owns the bar width, the fill glyphs and
 * their ASCII fallback, the accent, and the percentage readout.
 *
 * Here we draw one representative frame. To watch the bar fill IN PLACE right now, run the Rust `gallery`
 * example from the Ripht repository root: `cargo run -p ripht-console --example gallery`.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/progress.php
 *   composer -d php run example:progress
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\Progress;

/**
 * @return list<Element>
 */
function progress_demo(): array
{
    return [new Progress('downloading dependencies', 0.6)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(progress_demo());
}
