<?php

declare(strict_types=1);

/**
 * Capture sessions under the deterministic runtime that close with a press's key event still on its
 * way back, as when a test's assertion throws right after a press. 100 of them: the late reply must not
 * release the clock in the middle of the close, so every close succeeds.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Render\Line;
use Ripht\Console\Session\Capture;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

Runtime::deterministic()->run(static function (Context $c): void {
    $failed = 0;
    $last = null;
    for ($i = 0; $i < 100; $i++) {
        try {
            Capture::session($c, 40, 10, null, static function (Context $ctx, Capture $capture): void {
                $capture->console()->render(Line::of('screen'));
                $capture->press(new KeyEvent(KeyCode::Down, null));
            });
        } catch (\Throwable $error) {
            $failed++;
            $last = $error::class . ': ' . $error->getMessage();
        }
    }

    echo 'RESULT:' . json_encode(['failed' => $failed, 'last' => $last]) . "\n";
});
