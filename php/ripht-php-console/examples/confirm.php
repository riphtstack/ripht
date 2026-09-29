<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * CONFIRM — a yes/no prompt, non-Consumer. In a real app (Phase 5):
 *
 *   $ok = Confirm::fromEnv($ctx->carried(), 'proceed with install?', default: true)->run($ctx); // bool
 *
 * The reducer flips a boolean on arrow/y/n; the engine draws both options with the selected one accented
 * and the other muted. Here we draw one representative frame; live keys arrive at Phase 5.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/confirm.php
 *   composer -d php run example:confirm
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\Confirm;

/**
 * @return list<Element>
 */
function confirm_demo(): array
{
    return [new Confirm('proceed with install?', true)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(confirm_demo());
}
