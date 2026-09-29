<?php

declare(strict_types=1);

/** A spinner around one second of parked work: how many frames PHP sends and how often its loop wakes. */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Prompt\Spinner;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Time;

new Runtime()->run(static function (Context $c): void {
    $stats = DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): array {
        Spinner::fromEnv($console)->run($ctx, 'SPIN-IDLE', static function (Context $work): void {
            Time::sleep(1.0);
        });

        return $console instanceof DuplexConsole
            ? ['emits' => $console->emits(), 'bytes' => $console->emittedBytes(), 'wakes' => $console->wakes()]
            : [];
    });
    echo 'RESULT:' . json_encode($stats) . "\n";
});
