<?php

declare(strict_types=1);

/* A child line built from markup, drawn in a session: each styled part reaches the terminal in its role. */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Render\Child;
use Ripht\Console\Render\Text;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Time;

putenv('COLORTERM=truecolor');
putenv('NO_COLOR');
putenv('CLICOLOR_FORCE=1');
putenv('TERM=xterm-256color');

new Runtime()->run(static function (Context $c): void {
    DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): void {
        $console->render(new Child(Text::markup('[accent]SPAN-ACCENT[/] [muted]SPAN-MUTED[/] [error]SPAN-ERROR[/]')));
        Time::sleep(0.2);
    });
    echo 'RESULT:' . json_encode(['done' => true]) . "\n";
});
