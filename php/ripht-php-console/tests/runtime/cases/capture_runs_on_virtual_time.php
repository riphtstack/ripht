<?php

declare(strict_types=1);

/**
 * A capture session under the deterministic runtime. With the session open and nothing owed, a
 * one-second sleep returns at once with the virtual clock one second on. A press then frame, with a
 * virtual timer due half a second later, gets the key and the frame before that timer fires: the
 * session holds the clock while a reply is owed.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Render\Line;
use Ripht\Console\Session\Capture;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Time;

Runtime::deterministic()->run(static function (Context $c): void {
    $started = hrtime(true);
    $result = Capture::session($c, 40, 10, null, static function (Context $ctx, Capture $capture): array {
        $console = $capture->console();
        $events = $console->events($ctx);
        $console->render(Line::of('hello'));

        $before = Scheduler::current()->now();
        Time::sleep(1.0);
        $slept = (Scheduler::current()->now() - $before) / 1e9;

        $timer = new \ArrayObject(['fired' => false]);
        $ctx->spawn(static function (Context $t) use ($timer): void {
            Time::sleep(0.5);
            $timer['fired'] = true;
        });
        $pressed = $capture->press(new KeyEvent(KeyCode::Down, null));
        $key = $events->receive();
        $console->render(Line::of('after the key'));
        $text = $capture->frame();

        return [
            'slept' => $slept,
            'key_seq' => $key instanceof KeyEvent ? $key->seq : null,
            'pressed' => $pressed,
            'text' => $text,
            'timer_fired_before_the_frame' => $timer['fired'],
        ];
    });
    $result['real_seconds'] = (hrtime(true) - $started) / 1e9;

    echo 'RESULT:' . json_encode($result) . "\n";
});
