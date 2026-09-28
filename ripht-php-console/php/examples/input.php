<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * INPUT — a text prompt over the reactor, non-Consumer. The prompt parks kernel-woken on the terminal
 * event channel while other fibers run; each keystroke reduces pure state and re-emits a render-intent
 * the Rust engine draws. Ctrl-C cancels. No async/await.
 *
 * Runnable at Phase 5 (needs a ripht runtime carrying a Console capability). Run now and it reports the
 * missing capability instead of crashing.
 *
 * Run:
 *   composer -d php run example:input
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Input;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{name: string}
 */
function input_demo(): array
{
    $out = ['name' => ''];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        // A single prompt is CALLED directly — run() parks and returns the entered string.
        $out['name'] = Input::fromEnv($c->carried(), 'Your name')->run($c);
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(input_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
