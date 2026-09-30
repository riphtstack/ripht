<?php

declare(strict_types=1);

/**
 * An Input prompt parked on the alternate screen when SIGTERM arrives from outside: the runner signals this
 * process once SIGNAL-TARGET is drawn, and the wrapping shell reports how it ended and the terminal after.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Prompt\Input;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

echo 'PID:' . getmypid() . "\n";

new Runtime()->run(static function (Context $c): void {
    DuplexConsole::session($c, SessionMode::Alt, null, static fn (Context $ctx, Console $console): string
        => Input::fromEnv($console, 'SIGNAL-TARGET')->run($ctx));
    echo "RESULT:{\"unreachable\":true}\n";
});
