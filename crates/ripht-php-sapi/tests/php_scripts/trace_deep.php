<?php

declare(strict_types=1);

/**
 * Drives the tracer past its depth cap, which is the only way to exercise the
 * path where a `begin` is dropped but its matching `end` still fires.
 *
 * Without a guard, that `end` pops whatever is on top of the shadow stack —
 * closing a node that belongs to a different frame. The resulting tree still
 * has plausible names in a plausible order, which is exactly why this needs a
 * test rather than a reading.
 */

namespace Deep;

class Recur
{
    public function down(int $n): int
    {
        if ($n <= 0) {
            return 0;
        }

        return 1 + $this->down($n - 1);
    }
}

$recur = new Recur();
echo 'deep ok depth=', $recur->down(600), "\n";
