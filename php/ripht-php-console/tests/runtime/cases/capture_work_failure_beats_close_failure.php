<?php

declare(strict_types=1);

/* A work failure remains primary when closing the failed capture session also throws. */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Session\Capture;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

Runtime::deterministic(heldClockLimit: 0.5)->run(static function (Context $c): void {
    $expected = new \RuntimeException('work failed');
    $capture = null;
    $caught = null;
    try {
        Capture::session($c, 40, 10, null, static function (Context $ctx, Capture $active) use (&$capture, $expected): never {
            $capture = $active;
            $ctx->cancel();

            throw $expected;
        });
    } catch (\Throwable $fault) {
        $caught = [$fault === $expected, $fault::class, $fault->getMessage()];
    }

    $closed = null;
    try {
        $capture?->console()->guard();
    } catch (ConsoleFault $fault) {
        $closed = [$fault::class, $fault->getMessage()];
    }

    echo 'RESULT:' . json_encode(['caught' => $caught, 'closed' => $closed]) . "\n";
});
