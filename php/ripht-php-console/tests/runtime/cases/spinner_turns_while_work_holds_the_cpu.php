<?php

declare(strict_types=1);

/** A spinner around one second of PHP work that never parks. */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Prompt\Spinner;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): void {
        Spinner::fromEnv($console)->run($ctx, 'SPIN-BUSY', static function (Context $work): void {
            $until = hrtime(true) + 1_000_000_000;
            while (hrtime(true) < $until) {
                // CPU work that holds the carrier thread.
            }
        });
    });
    echo 'RESULT:' . json_encode(['done' => true]) . "\n";
});
