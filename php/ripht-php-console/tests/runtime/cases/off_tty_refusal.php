<?php

declare(strict_types=1);

/**
 * Opening a console session off a terminal is refused. The runner starts this case with stdin on
 * /dev/null and stdout on a pipe, so the handler answers the config frame with a refusal and
 * `open()` throws. When the session opens anyway it is closed at once, so the case still ends.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    try {
        DuplexConsole::open($c, SessionMode::Inline)->close();
        $result = ['opened' => true];
    } catch (\Throwable $e) {
        $result = ['opened' => false, 'class' => $e::class, 'message' => $e->getMessage()];
    }

    echo 'RESULT:' . json_encode($result) . "\n";
});
