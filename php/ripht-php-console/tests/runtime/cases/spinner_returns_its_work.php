<?php

declare(strict_types=1);

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Console\Prompt\Spinner;
use Ripht\Time;

/** A spinner animates while its work runs and returns the work's result when it finishes. */
new Runtime()->run(static function (Context $c): void {
    $result = DuplexConsole::session($c, SessionMode::Inline, null, static fn (Context $ctx, Console $console): string => Spinner::fromEnv($console)->run($ctx, 'Working', static function (Context $work): string {
        Time::sleep(0.5);

        return 'done';
    }));
    echo 'RESULT:' . json_encode(['result' => $result, 'stty' => shell_exec('stty -a')]) . "\n";
});
