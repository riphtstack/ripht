<?php

declare(strict_types=1);

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Console\Prompt\Input;

/**
 * Ctrl-C at a prompt is a key in raw mode; the prompt cancels its scope, the cancellation reaches the
 * script, and the terminal is restored by the time the script sees it.
 */
new Runtime()->run(static function (Context $c): void {
    $caught = null;
    try {
        DuplexConsole::session($c, SessionMode::Alt, null, static fn (Context $ctx, Console $console): string => Input::fromEnv($console, 'Name')->run($ctx));
    } catch (\Throwable $error) {
        $caught = $error::class;
    }
    echo 'RESULT:' . json_encode(['caught' => $caught, 'stty' => shell_exec('stty -a')]) . "\n";
});
