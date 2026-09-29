<?php

declare(strict_types=1);

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Console\Terminal\ResizeEvent;
use Ripht\Time;

/** A terminal resize during a session arrives as a `ResizeEvent` carrying the new size. */
new Runtime()->run(static function (Context $c): void {
    $size = DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): ?array {
        $events = $console->events($ctx);
        Time::sleep(0.3);
        shell_exec('stty cols 100 rows 30');
        $deadline = microtime(true) + 5.0;
        while (microtime(true) < $deadline) {
            $event = $events->receive();
            if ($event instanceof ResizeEvent) {
                return ['columns' => $event->columns, 'rows' => $event->rows];
            }
        }

        return null;
    });
    echo 'RESULT:' . json_encode(['size' => $size]) . "\n";
});
