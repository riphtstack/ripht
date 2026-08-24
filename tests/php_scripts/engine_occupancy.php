<?php

// Parks inside a Ripht native so the test's main thread can probe the engine
// while this thread is provably inside engine code rather than inside PHP.
\ripht_engine_park();

echo "parked\n";
