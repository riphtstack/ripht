<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * INTEROP — the OPT-IN Revolt bridge, non-Consumer. `Ripht\Interop\Revolt::run`
 * runs an existing Amp / React (Revolt) coroutine to completion inside a ripht
 * process, so a ripht app can consume an Amp library. This is NOT the app surface
 * (the bridge runs Amp on Revolt's own loop, not unified with the ripht reactor —
 * see the class docblock). Use ripht's own primitives for ripht-native work.
 *
 * Run (from the ripht-php crate root):
 *   ./target/debug/run_php php/examples/interop.php
 *   composer -d php run example:interop
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Interop\Revolt;

use function Amp\delay;

/**
 * @return array{amp_result: string, doubled: int}
 */
function interop_demo(): array
{
    /** An Amp coroutine using a real Amp primitive (delay), run via the bridge. */
    $amp = Revolt::run(static function (): string {
        delay(0.005);

        return 'amp-coroutine-ran';
    });

    /** The bridge returns the coroutine's value, usable in ordinary PHP. */
    $doubled = Revolt::run(static fn (): int => 21 * 2);

    return [
        'amp_result' => is_string($amp) ? $amp : '',
        'doubled' => is_int($doubled) ? $doubled : 0,
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(interop_demo(), JSON_PRETTY_PRINT), "\n";
}
