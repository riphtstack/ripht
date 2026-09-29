<?php

declare(strict_types=1);

/**
 * Generality proof + interop. A PLAIN PHP app runs end-to-end on the mechanism,
 * straight-line and no await; and the opt-in Revolt bridge runs an existing Amp
 * library in the same process.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/generality.php
 */

require __DIR__ . '/../vendor/autoload.php';
/** Defines plain_app_demo(); the guard prevents auto-run. */
require __DIR__ . '/../examples/plain_app.php';

use Ripht\Interop\Revolt;

use function Amp\delay;
use function Ripht\Examples\plain_app_demo;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** 1) The plain app runs on the mechanism, concurrently, no await. */
$app = plain_app_demo();
$assert($app['sources'] === 4, 'the plain app processed all four sources');
$assert($app['total_len'] === 19, 'it aggregated the results (alpha+beta+gamma+delta = 19)');
$assert($app['concurrent'] === true, 'the four I/O fetches ran concurrently (transparent scheduling, no await)');

/** 2) Opt-in interop: an existing Amp coroutine (using Amp\delay) runs via the bridge. */
$amp = Revolt::run(static function (): string {
    /** A real Amp primitive on the Revolt loop. */
    delay(0.005);
    return 'amp-ran';
});
$assert($amp === 'amp-ran', 'the Revolt bridge ran an Amp coroutine to completion');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
