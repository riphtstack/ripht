<?php

declare(strict_types=1);

/**
 * Keys go to the region that subscribed last, and back to the one before it once that region closes.
 * The runner types `x` when B-READY is drawn and `y` when A-READY is drawn.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Render\Message;
use Ripht\Console\Render\Tone;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    $keys = DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): array {
        if (!$console instanceof DuplexConsole) {
            return [];
        }
        $char = static fn (mixed $event): ?string => $event instanceof KeyEvent ? $event->char : null;

        $first = $console->events($ctx);
        $second = $console->region();
        $secondEvents = $second->events($ctx);
        $second->render(new Message(Tone::Info, 'B-READY'));
        $toSecond = $char($secondEvents->receive());
        $second->close();

        $console->render(new Message(Tone::Info, 'A-READY'));
        $toFirst = $char($first->receive());

        return ['second' => $toSecond, 'first' => $toFirst];
    });
    echo 'RESULT:' . json_encode($keys) . "\n";
});
