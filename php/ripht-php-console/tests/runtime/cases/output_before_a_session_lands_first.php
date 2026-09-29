<?php

declare(strict_types=1);

/**
 * Output written before a session opens reaches the terminal before the session's first draw. A
 * partial line (no newline) would otherwise sit in the host's buffered stdout while the handler draws
 * straight to the terminal, and land after it.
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
    echo 'EARLY-PARTIAL-LINE';

    DuplexConsole::session(
        $c,
        SessionMode::Alt,
        null,
        static function (Context $ctx, Console $console): void {
            $console->render(new Heading('SESSION-DRAW', Level::Title));
        },
    );

    echo "\nRESULT:" . json_encode(['done' => true]) . "\n";
});
