<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * CONCURRENT PROMPTS — THE HEADLINE. A MultiSelect and a background fetch (shown with a
 * Spinner) run CONCURRENTLY under one Context, on the reactor, zero-poll: the user navigates the list
 * while the fetch runs and the spinner animates. A Ctrl-C cancels the WHOLE scope — every fiber settles
 * as one Cancelled and the terminal restores. No blocking PHP prompt library can do this.
 *
 * Under `ripht run`, inside a session's work (`DuplexConsole::session($c, $mode, null, $work)`, where
 * `$work` receives `(Context $ctx, DuplexConsole $console)`):
 *
 *   $list = $console->region();
 *   $spin = $console->region();
 *   [$features, $defaults] = $ctx->parallel([
 *       static fn (Context $x): array  => new MultiSelect($list, 'Enable features', $choices)->run($x),
 *       static fn (Context $x): string => new Spinner($spin)->run($x, 'loading defaults', $fetch),
 *   ]);
 *
 * Each component draws in its own region, and the session composes the regions into one frame; the
 * keys go to the list, the region that subscribed to events.
 *
 * Here we draw one representative frame of the two widgets composed under that scope. Live concurrency and
 * one-Cancelled-for-all need the Ripht runtime's console session.
 *
 * Run (from the package root):
 *   ripht run examples/concurrent_prompts.php
 *   bin/ripht run examples/concurrent_prompts.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\Heading;
use Ripht\Console\Render\Level;
use Ripht\Console\Render\MultiChoiceList;
use Ripht\Console\Render\Spinner;

/**
 * @return list<Element>
 */
function concurrent_prompts_demo(): array
{
    return [
        new Heading('Enable features', Level::Section),
        new MultiChoiceList('features', ['auth', 'cache', 'queue'], 1, [0]),
        new Spinner('loading defaults'),
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(concurrent_prompts_demo());
}
