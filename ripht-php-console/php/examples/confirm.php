<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * CONFIRM — a yes/no prompt, non-Consumer. Returns a bool. Runnable at Phase 5.
 *
 * Run: composer -d php run example:confirm
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Confirm;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{proceed: bool}
 */
function confirm_demo(): array
{
    $out = ['proceed' => false];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        $out['proceed'] = Confirm::fromEnv($c->carried(), 'Proceed with install?', true)->run($c);
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(confirm_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
