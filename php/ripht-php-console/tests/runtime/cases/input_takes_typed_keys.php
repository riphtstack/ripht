<?php

declare(strict_types=1);

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Console\Prompt\Input;

/** Typed keys drive the input prompt to its answer: `abc` then Enter returns `abc`. */
new Runtime()->run(static function (Context $c): void {
    $answer = DuplexConsole::session($c, SessionMode::Inline, null, static fn (Context $ctx, Console $console): string => Input::fromEnv($console, 'Name')->run($ctx));
    echo 'RESULT:' . json_encode(['answer' => $answer, 'stty' => shell_exec('stty -a')]) . "\n";
});
