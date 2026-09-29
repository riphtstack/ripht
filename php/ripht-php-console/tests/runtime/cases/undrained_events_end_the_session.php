<?php

declare(strict_types=1);

/**
 * A session whose events are never read ends rather than drop one. The work never touches
 * `events()` and sleeps, which keeps the duplex loop delivering; meanwhile the runner types 3000
 * keys, more than the event channel holds. The render after the sleep must fail with a
 * `ConsoleFault`.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Heading;
use Ripht\Console\Render\Level;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Time;

new Runtime()->run(static function (Context $c): void {
    $fault = DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): ?string {
        Time::sleep(1.5);
        try {
            $console->render(new Heading('after the flood', Level::Section));
        } catch (ConsoleFault $e) {
            return $e->getMessage();
        }

        return null;
    });

    echo 'RESULT:' . json_encode(['faulted' => $fault !== null, 'fault' => $fault, 'stty' => shell_exec('stty -a')]) . "\n";
});
