<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * MULTISELECT — a multi-choice list, non-Consumer. Space toggles the active row; Enter returns the
 * selected values as a list. Selections track the original index, so filtering never drops them.
 * Runnable at Phase 5.
 *
 * Run: composer -d php run example:multiselect
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Choice;
use Ripht\Console\Prompt\MultiSelect;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{features: list<string>}
 */
function multiselect_demo(): array
{
    $out = ['features' => []];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        $out['features'] = MultiSelect::fromEnv($c->carried(), 'Enable features', [
            new Choice('Authentication', 'auth'),
            new Choice('Caching', 'cache'),
            new Choice('Queues', 'queue'),
            new Choice('WebSockets', 'ws'),
        ])->run($c);
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(multiselect_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
