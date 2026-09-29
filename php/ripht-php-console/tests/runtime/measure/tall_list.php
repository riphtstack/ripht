<?php

declare(strict_types=1);

/** A 200-item select drawn inline on a 24-row terminal: how tall the frames get, and how far repaint rewinds. */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Prompt\Choice;
use Ripht\Console\Prompt\Select;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

shell_exec('stty rows 24 cols 80');

new Runtime()->run(static function (Context $c): void {
    $choices = array_map(static fn (int $i): Choice => new Choice("item-{$i}", "item-{$i}"), range(1, 200));
    $answer = DuplexConsole::session($c, SessionMode::Inline, null, static fn (Context $ctx, Console $console): string => Select::fromEnv($console, 'TALL-LIST', $choices)->run($ctx));
    echo 'RESULT:' . json_encode(['answer' => $answer]) . "\n";
});
