<?php

declare(strict_types=1);

/**
 * The frame rendered last before a session ends reaches the terminal, and output echoed inside the
 * session lands only after the terminal is restored. The work renders one heading and echoes one line,
 * then returns at once, with no park in between for the duplex to flush on.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Render\Heading;
use Ripht\Console\Render\Level;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    DuplexConsole::session(
        $c,
        SessionMode::Alt,
        null,
        static function (Context $ctx, Console $console): void {
            $console->render(new Heading('LAST-FRAME', Level::Title));
            echo "HELD-ECHO\n";
        },
    );

    echo 'RESULT:' . json_encode(['done' => true, 'stty' => shell_exec('stty -a')]) . "\n";
});
