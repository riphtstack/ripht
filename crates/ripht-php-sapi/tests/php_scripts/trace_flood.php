<?php

declare(strict_types=1);

// More calls than a trace holds, all made while run() is open.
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
