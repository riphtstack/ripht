<?php

declare(strict_types=1);

/**
 * PHP spinning in a loop that never parks, on the alternate screen, when SIGTERM arrives from outside.
 * No fiber can see a cancel, so only the forced exit ends the run; the wrapping shell reports how it
 * ended and the terminal after.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Render\Message;
use Ripht\Console\Render\Tone;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

echo 'PID:' . getmypid() . "\n";

new Runtime()->run(static function (Context $c): void {
    DuplexConsole::session($c, SessionMode::Alt, null, static function (Context $ctx, Console $console): void {
        $console->render(new Message(Tone::Info, 'BUSY-TARGET'));
        $console->flush();
        $until = hrtime(true) + 10_000_000_000;
        while (hrtime(true) < $until) {
            // CPU work that never parks.
        }
    });
    echo "RESULT:{\"unreachable\":true}\n";
});
