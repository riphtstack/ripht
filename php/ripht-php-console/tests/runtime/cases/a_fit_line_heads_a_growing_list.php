<?php

declare(strict_types=1);

/**
 * A screen in one column layout: a fit hint line, a 50-item listing that grows, and a fit footer
 * line, on a 30-line terminal. The case then shortens the terminal to 12 lines and draws nothing
 * more, so the last frame is the handler's own re-layout: one line each for the hint and the footer,
 * and the listing in what is left.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Render\Layout;
use Ripht\Console\Render\Line;
use Ripht\Console\Render\Listing;
use Ripht\Console\Render\Pane;
use Ripht\Console\Render\Text;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Time;

shell_exec('stty rows 30 cols 80');

$screen = Layout::column([
    Pane::fit(Line::of('HINT-LINE q quit')),
    Pane::grow(1, new Listing(array_map(static fn (int $i): Text => new Text("item-{$i}"), range(0, 49)), 'open')),
    Pane::fit(Line::of('FOOTER-LINE 50 open')),
]);

new Runtime()->run(static function (Context $c) use ($screen): void {
    $drawn = DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console) use ($screen): int {
        $console->render($screen);
        Time::sleep(0.3);
        shell_exec('stty rows 12');
        Time::sleep(0.5);

        return 1;
    });
    echo 'RESULT:' . json_encode(['drawn' => $drawn]) . "\n";
});
