<?php

declare(strict_types=1);

/**
 * A capture session off a terminal (stdin is /dev/null, where a terminal session is refused): a screen
 * of a fit hint line, a 50-item listing that grows and a fit footer, at 80 x 30. The case takes a
 * frame, presses Down, resizes to 60 x 12, takes another frame, and then renders a report layout whose
 * captured text it compares with the `ripht-console-render ascii` binary's output for the same wire.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Render\Child;
use Ripht\Console\Render\Facts;
use Ripht\Console\Render\Layout;
use Ripht\Console\Render\Line;
use Ripht\Console\Render\Listing;
use Ripht\Console\Render\Message;
use Ripht\Console\Render\Pane;
use Ripht\Console\Render\Text;
use Ripht\Console\Render\Tone;
use Ripht\Console\Render\Wire;
use Ripht\Console\Session\Capture;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Console\Terminal\ResizeEvent;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

$screen = Layout::column([
    Pane::fit(Line::of('HINT q quit')),
    Pane::grow(1, new Listing(array_map(static fn (int $i): Text => new Text("item-{$i}"), range(0, 49)), 'open')),
    Pane::fit(Line::of('FOOT 50 open')),
]);
$report = Layout::column([
    Pane::fit(new Facts([['queue', new Text('backed up')], ['open', new Text('3')]], 'desk')),
    Pane::fit(new Listing([new Text('disk full'), new Text('p99 over 2s')], 'alerts')),
    Pane::fit(Line::of(Text::markup('[accent]q[/] quit  [muted]a acknowledge[/]'))),
    Pane::fit(new Child(new Text('Cannot call method update() on User|null.'))),
    Pane::fit(new Message(Tone::Success, 'all systems nominal', 'run desk digest')),
]);

new Runtime()->run(static function (Context $c) use ($screen, $report): void {
    $result = Capture::session($c, 80, 30, null, static function (Context $ctx, Capture $capture) use ($screen, $report): array {
        $console = $capture->console();
        $events = $console->events($ctx);
        $console->render($screen);
        $tall = $capture->frame();

        $pressed = $capture->press(new KeyEvent(KeyCode::Down, null));
        $key = $events->receive();
        $resizedTo = $capture->resize(60, 12);
        $resized = $events->receive();
        $short = $capture->frame();

        $capture->resize(80, 30);
        $events->receive();
        $console->render($report);

        return [
            'tall' => $tall,
            'short' => $short,
            'key' => $key instanceof KeyEvent ? ['code' => $key->code?->name, 'seq' => $key->seq, 'pressed' => $pressed] : null,
            'resize' => $resized instanceof ResizeEvent ? ['columns' => $resized->columns, 'rows' => $resized->rows, 'seq' => $resized->seq, 'sent' => $resizedTo] : null,
            'report' => $capture->frame(),
        ];
    });

    $engine = proc_open([__DIR__ . '/../../../bin/ripht-console-render', 'ascii'], [0 => ['pipe', 'r'], 1 => ['pipe', 'w']], $pipes);
    fwrite($pipes[0], json_encode(Wire::encode([$report]), JSON_THROW_ON_ERROR));
    fclose($pipes[0]);
    $result['binary'] = stream_get_contents($pipes[1]);
    fclose($pipes[1]);
    proc_close($engine);

    echo 'RESULT:' . json_encode($result) . "\n";
});
