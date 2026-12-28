<?php

declare(strict_types=1);

/**
 * Parks inside a Ripht native so the test's main thread can probe the engine
 * while this thread is provably inside engine code rather than inside PHP.
 */
if (\ripht_missing_frame_fallback() !== true) {
    throw new \RuntimeException('missing-frame fallback was not written');
}

\ripht_engine_park();

echo "parked\n";
