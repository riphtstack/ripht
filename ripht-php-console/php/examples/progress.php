<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * PROGRESS — a determinate bar around work, non-Consumer. No timer: the work is handed a report(ratio)
 * callback and the bar redraws only when it advances. The engine draws the fill + percentage. Runnable
 * at Phase 5.
 *
 * Run: composer -d php run example:progress
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Progress;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{copied: int}
 */
function progress_demo(): array
{
    $out = ['copied' => 0];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        $out['copied'] = Progress::fromEnv($c->carried())->run(
            $c,
            'copying files',
            static function (Context $c, callable $report): int {
                $total = 10;
                for ($done = 0; $done <= $total; $done++) {
                    $report($done / $total);
                }

                return $total;
            },
        );
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(progress_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
