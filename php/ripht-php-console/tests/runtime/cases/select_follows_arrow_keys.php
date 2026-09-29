<?php

declare(strict_types=1);

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Console\Prompt\Choice;
use Ripht\Console\Prompt\Select;

/** Arrow keys move the selection: Down, Down, Enter picks the third choice. */
new Runtime()->run(static function (Context $c): void {
    $answer = DuplexConsole::session($c, SessionMode::Inline, null, static fn (Context $ctx, Console $console): string => Select::fromEnv($console, 'Pick', [
        new Choice('One', 'one'),
        new Choice('Two', 'two'),
        new Choice('Three', 'three'),
    ])->run($ctx));
    echo 'RESULT:' . json_encode(['answer' => $answer, 'stty' => shell_exec('stty -a')]) . "\n";
});
