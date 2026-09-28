<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * CANCELLATION — one model, non-Consumer. A deadline and a Ctrl-C both surface as the SAME `Cancelled`
 * outcome, and the terminal is restored either way (raw mode left via `finally`). Here a 5-second
 * deadline bounds an input; whether it elapses or the user hits Ctrl-C, the result is `cancelled`.
 * Runnable at Phase 5.
 *
 * Run: composer -d php run example:cancellation
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Input;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{outcome: string}
 */
function cancellation_demo(): array
{
    $out = ['outcome' => 'ran'];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        // parallel() surfaces the outcome as a Completion, so a deadline cancel is observable as a value.
        $results = $c->withDeadline(5.0)->parallel([
            static fn (Context $x): string => Input::fromEnv($x->carried(), 'Name (5s)')->run($x),
        ]);
        $out['outcome'] = $results[0]->cancelled ? 'cancelled (deadline or Ctrl-C)' : 'answered';
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(cancellation_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
