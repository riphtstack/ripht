<?php

declare(strict_types=1);

/**
 * Capture sessions on one long-lived scope, as a test suite opens them: 200 to warm up, then 1000 more,
 * each rendering a line, taking a frame and closing. The PHP heap after a collection must not grow with
 * the session count: a closed session leaves nothing reachable.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Render\Line;
use Ripht\Console\Session\Capture;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    $one = static function () use ($c): void {
        Capture::session($c, 40, 10, null, static function (Context $ctx, Capture $capture): void {
            $capture->console()->render(Line::of('screen'));
            $capture->frame();
        });
    };
    for ($i = 0; $i < 200; $i++) {
        $one();
    }
    gc_collect_cycles();
    $before = memory_get_usage();
    for ($i = 0; $i < 1000; $i++) {
        $one();
    }
    gc_collect_cycles();

    echo 'RESULT:' . json_encode(['grew' => memory_get_usage() - $before]) . "\n";
});
