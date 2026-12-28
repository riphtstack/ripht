<?php

declare(strict_types=1);

/**
 * Fills the tracer's node arena while an outer frame is still open.
 *
 * This is the corruption case the depth cap cannot reach. Once the arena is
 * full, `leaf()` begins are dropped but their ends still fire — and an end that
 * pops without checking identity closes the *outer* node while its children are
 * still running. The tree then contains a parent that finished before its own
 * child, which is precisely what the containment assertion is for.
 */

namespace Flood;

class Runner
{
    public function leaf(int $n): int
    {
        return $n + 1;
    }

    public function run(int $count): int
    {
        $total = 0;
        for ($i = 0; $i < $count; $i++) {
            $total += $this->leaf($i);
        }

        return $total;
    }
}

$runner = new Runner();
echo 'flood ok total=', $runner->run(70000), "\n";
