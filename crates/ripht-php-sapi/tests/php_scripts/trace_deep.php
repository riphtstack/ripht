<?php

declare(strict_types=1);

// A recursion deeper than the tracer records.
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
