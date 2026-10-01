<?php

declare(strict_types=1);

/**
 * 100 capture sessions in a row under the deterministic runtime, each rendering, taking a frame and
 * closing. Each close waits on the handler, and the session holds the virtual clock through it, so no
 * close times out on a deadline the clock jumped to.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Render\Line;
use Ripht\Console\Session\Capture;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

Runtime::deterministic()->run(static function (Context $c): void {
    $failed = 0;
    $last = null;
    for ($i = 0; $i < 100; $i++) {
        try {
            Capture::session($c, 40, 10, null, static function (Context $ctx, Capture $capture): void {
                $capture->console()->render(Line::of('screen'));
                $capture->frame();
            });
        } catch (\Throwable $error) {
            $failed++;
            $last = $error::class . ': ' . $error->getMessage();
        }
    }

    echo 'RESULT:' . json_encode(['failed' => $failed, 'last' => $last]) . "\n";
});
