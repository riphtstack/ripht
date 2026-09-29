<?php

declare(strict_types=1);

/**
 * A session whose work throws still closes: the work draws once on the alternate screen, then throws,
 * and the throw reaches the caller outside `session()`. `stty -a`, read straight after `session()`
 * returns, shows the terminal already restored.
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
    $caught = false;
    try {
        DuplexConsole::session($c, SessionMode::Alt, null, static function (Context $ctx, Console $console): void {
            $console->render(new Heading('drawn before the throw', Level::Section));

            throw new \RuntimeException('boom');
        });
    } catch (\RuntimeException $e) {
        $caught = $e->getMessage() === 'boom';
    }

    echo 'RESULT:' . json_encode(['caught' => $caught, 'stty' => shell_exec('stty -a')]) . "\n";
});
