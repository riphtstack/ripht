<?php

declare(strict_types=1);

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Prompt\Confirm;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/* `y` then Enter confirms. */
new Runtime()->run(static function (Context $c): void {
    $answer = DuplexConsole::session($c, SessionMode::Inline, null, static fn (Context $ctx, Console $console): bool => new Confirm($console, 'Proceed?')->run($ctx));
    echo 'RESULT:' . json_encode(['answer' => $answer, 'stty' => shell_exec('stty -a')]) . "\n";
});
