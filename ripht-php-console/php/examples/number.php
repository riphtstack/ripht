<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * NUMBER — a bounded number stepper, non-Consumer. Typing edits the value; Up/Down step it (clamped);
 * Enter returns the parsed float. Runnable at Phase 5.
 *
 * Run: composer -d php run example:number
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Number;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{workers: float}
 */
function number_demo(): array
{
    $out = ['workers' => 0.0];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        $out['workers'] = Number::fromEnv($c->carried(), 'Worker count', min: 1.0, max: 16.0, step: 1.0, default: 4.0)->run($c);
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(number_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
