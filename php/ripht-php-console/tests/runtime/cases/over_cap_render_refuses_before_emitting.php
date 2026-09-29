<?php

declare(strict_types=1);

/**
 * A render body past the session frame cap is refused on the PHP side, before anything reaches the
 * handler, so the session survives it: the next ordinary render goes through.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Heading;
use Ripht\Console\Render\Level;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Console\Session\SessionWire;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    $result = DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): array {
        $refused = false;
        try {
            $console->render(new Heading(str_repeat('a', SessionWire::MAX_FRAME + 1), Level::Section));
        } catch (ConsoleFault) {
            $refused = true;
        }

        try {
            $console->render(new Heading('still drawing', Level::Section));
            $afterOk = true;
        } catch (ConsoleFault) {
            $afterOk = false;
        }

        return ['refused' => $refused, 'after_ok' => $afterOk];
    });

    echo 'RESULT:' . json_encode($result) . "\n";
});
