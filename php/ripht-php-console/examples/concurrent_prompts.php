<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * CONCURRENT PROMPTS — THE HEADLINE. A MultiSelect and a background fetch (shown with a
 * Spinner) run CONCURRENTLY under one Context, on the reactor, zero-poll: the user navigates the list
 * while the fetch runs and the spinner animates. A Ctrl-C cancels the WHOLE scope — every fiber settles
 * as one Cancelled and the terminal restores. No blocking PHP prompt library can do this.
 *
 * Under `ripht run`:
 *
 *   new Runtime()->run(static function (Context $c): void {
 *       [$features, $defaults] = $c->parallel([
 *           static fn (Context $x): array  => MultiSelect::fromEnv($x->carried(), 'Enable features', $choices)->run($x),
 *           static fn (Context $x): string => Spinner::fromEnv($x->carried())->run($x, 'loading defaults', $fetch),
 *       ]);
 *   });
 *
 * Here we draw one representative frame of the two widgets composed under that scope. Live concurrency and
 * one-Cancelled-for-all need the Ripht runtime's console session.
 *
 * Run (from the package root):
 *   ~/.ripht/php/bin/php examples/concurrent_prompts.php
 *   composer run example:concurrent_prompts
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\Heading;
use Ripht\Console\Render\Level;
use Ripht\Console\Render\MultiChoiceList;
use Ripht\Console\Render\Spinner;

/**
 * @return list<Element>
 */
function concurrent_prompts_demo(): array
{
    // Two fibers under one scope, drawn as the frame they compose: the interactive list and the
    // background fetch's spinner, side by side in the transcript.
    return [
        new Heading('Enable features', Level::Section),
        new MultiChoiceList('features', ['auth', 'cache', 'queue'], 1, [0]),
        new Spinner('loading defaults', 4),
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(concurrent_prompts_demo());
}
