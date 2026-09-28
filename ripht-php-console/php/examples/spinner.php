<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * SPINNER — animate while work runs, non-Consumer. The spinner is a fiber under a child scope bumping a
 * frame number on a clock; it runs CONCURRENTLY with the work and stops when the work settles (cancel
 * cascade). The engine owns the frame glyphs. Runnable at Phase 5.
 *
 * Run: composer -d php run example:spinner
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Spinner;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{result: int}
 */
function spinner_demo(): array
{
    $out = ['result' => 0];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        $out['result'] = Spinner::fromEnv($c->carried())->run($c, 'building the runtime', static function (Context $c): int {
            // At Phase 5 this parks on real I/O while the spinner animates alongside it.
            return 42;
        });
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(spinner_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
