<?php

declare(strict_types=1);

/**
 * Two panes side by side (a 50-item list that grows, and a 24-column facts panel) above a full-width
 * row, on a 100-column terminal. The runner types ten Downs once the frame is drawn; the case then
 * narrows the terminal to 60 columns and draws nothing more, so the last frame is the handler's own
 * re-layout.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Render\ChoiceList;
use Ripht\Console\Render\Child;
use Ripht\Console\Render\Facts;
use Ripht\Console\Render\Layout;
use Ripht\Console\Render\Pane;
use Ripht\Console\Render\Text;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Time;

shell_exec('stty rows 24 cols 100');

$frame = static fn (int $active): Layout => Layout::column([
    Pane::fixed(12, Layout::row([
        Pane::grow(1, new ChoiceList('Pick', array_map(static fn (int $i): string => "item-{$i}", range(0, 49)), $active)),
        Pane::fixed(24, new Facts([['queue', new Text('FACT-VALUE')]], null)),
    ], gap: 2)),
    Pane::fixed(1, new Child(new Text('FULL-WIDTH-ROW'))),
]);

new Runtime()->run(static function (Context $c) use ($frame): void {
    $active = DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console) use ($frame): int {
        $events = $console->events($ctx);
        $active = 0;
        $console->render($frame($active));
        while ($active < 10) {
            $event = $events->receive();
            if ($event instanceof KeyEvent && $event->code === KeyCode::Down) {
                $active++;
                $console->render($frame($active));
            }
        }
        Time::sleep(0.3);
        shell_exec('stty cols 60');
        Time::sleep(0.5);

        return $active;
    });
    echo 'RESULT:' . json_encode(['active' => $active]) . "\n";
});
