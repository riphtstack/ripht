<?php

declare(strict_types=1);

/**
 * A capture session holding the deterministic clock for a reply that never comes. Past the runtime's
 * held-clock limit (half a second here) the session's channel is ended, and the session says so: the
 * next call throws `ConsoleFault::broken()`, and so does a close that would otherwise return quietly.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Line;
use Ripht\Console\Session\Capture;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Time;

Runtime::deterministic(heldClockLimit: 0.5)->run(static function (Context $c): void {
    $started = hrtime(true);
    $faults = [];
    $capture = Capture::open($c, 40, 10);
    $capture->console()->render(Line::of('screen'));
    // A reply owed that the handler was never asked for: the hold cannot end on its own.
    $capture->console()->owe();
    try {
        Time::sleep(1.0);
        $capture->frame();
    } catch (ConsoleFault $fault) {
        $faults[] = $fault->getMessage();
    }
    try {
        $capture->close();
    } catch (ConsoleFault $fault) {
        $faults[] = $fault->getMessage();
    }

    echo 'RESULT:' . json_encode(['faults' => $faults, 'seconds' => (hrtime(true) - $started) / 1e9]) . "\n";
});
