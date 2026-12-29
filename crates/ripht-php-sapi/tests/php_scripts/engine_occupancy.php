<?php

declare(strict_types=1);

/**
 * Parks inside a Ripht native so the test's main thread can probe the engine
 * while this thread is provably inside engine code rather than inside PHP.
 */
if (\ripht_missing_frame() !== null) {
    throw new \RuntimeException('a call without a frame did not return null');
}

\ripht_engine_park();

echo "parked\n";
