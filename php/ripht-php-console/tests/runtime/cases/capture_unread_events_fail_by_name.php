<?php

declare(strict_types=1);

/**
 * A capture session whose test presses 1100 keys and never reads the events they come back as. The
 * 1024-deep events channel fills, and the session ends: the next call throws a ConsoleFault naming
 * why, instead of the test hanging on a frame that will not come.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Line;
use Ripht\Console\Session\Capture;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    $started = hrtime(true);
    $result = ['faulted' => false, 'message' => null];
    try {
        Capture::session($c, 40, 10, null, static function (Context $ctx, Capture $capture): void {
            $capture->console()->render(Line::of('screen'));
            for ($i = 0; $i < 1100; $i++) {
                $capture->press(new KeyEvent(KeyCode::Down, null));
            }
            $capture->frame();
        });
    } catch (ConsoleFault $fault) {
        $result = ['faulted' => true, 'message' => $fault->getMessage()];
    }
    $result['seconds'] = (hrtime(true) - $started) / 1e9;

    echo 'RESULT:' . json_encode($result) . "\n";
});
