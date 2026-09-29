<?php

declare(strict_types=1);

/** A progress bar reported 1000 times across one second of PHP work that never parks. */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Prompt\Progress;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): void {
        Progress::fromEnv($console)->run($ctx, 'PROGRESS-BUSY', static function (Context $work, callable $report): void {
            for ($step = 1; $step <= 1000; $step++) {
                $until = hrtime(true) + 1_000_000;
                while (hrtime(true) < $until) {
                    // One millisecond of CPU work per step.
                }
                $report($step / 1000);
            }
        });
    });
    echo 'RESULT:' . json_encode(['done' => true]) . "\n";
});
