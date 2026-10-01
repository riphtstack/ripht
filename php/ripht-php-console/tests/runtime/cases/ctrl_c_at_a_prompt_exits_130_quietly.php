<?php

declare(strict_types=1);

/**
 * An `Input` prompt in a capture session, and Ctrl-C pressed while it waits. The prompt interrupts its
 * scope, nothing catches it, and the process ends quietly with status 130, the shell's status for an
 * interrupt: no fatal error and no stack trace.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Prompt\Input;
use Ripht\Console\Session\Capture;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    Capture::session($c, 40, 10, null, static function (Context $ctx, Capture $capture): void {
        $ctx->spawn(static function (Context $presser) use ($capture): void {
            $capture->press(new KeyEvent(null, 'c', ctrl: true));
        });
        new Input($capture->console(), 'Name')->run($ctx);
    });
});
