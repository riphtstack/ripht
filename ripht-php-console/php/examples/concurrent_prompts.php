<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * CONCURRENT PROMPTS — THE HEADLINE, non-Consumer. A MultiSelect and a background fetch (shown with a
 * Spinner) run CONCURRENTLY under one Context via `parallel`: the user navigates the list while the
 * fetch runs and the spinner animates, all on the reactor, zero-poll. A Ctrl-C cancels the WHOLE scope
 * — every fiber settles as one Cancelled and the terminal restores. No blocking PHP prompt library can
 * do this. Runnable at Phase 5.
 *
 * Run: composer -d php run example:concurrent_prompts
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Choice;
use Ripht\Console\Prompt\MultiSelect;
use Ripht\Console\Prompt\Spinner;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array<string, mixed>
 */
function concurrent_prompts_demo(): array
{
    $out = ['features' => [], 'defaults' => null, 'outcome' => 'ran'];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        // Two fibers under ONE scope: the interactive prompt and the background work run together.
        $results = $c->parallel([
            static fn (Context $x): array => MultiSelect::fromEnv($x->carried(), 'Enable features', [
                new Choice('Authentication', 'auth'),
                new Choice('Caching', 'cache'),
                new Choice('Queues', 'queue'),
            ])->run($x),
            static fn (Context $x): string => Spinner::fromEnv($x->carried())->run(
                $x,
                'loading defaults',
                static fn (Context $x): string => 'defaults-loaded',
            ),
        ]);

        // Each settles as a Completion. A Ctrl-C cancels the whole scope → both are Cancelled together.
        $out['features'] = $results[0]->valueOr([]);
        $out['defaults'] = $results[1]->valueOr(null);
        $out['outcome'] = $results[0]->cancelled ? 'cancelled together' : 'completed together';
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(concurrent_prompts_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
