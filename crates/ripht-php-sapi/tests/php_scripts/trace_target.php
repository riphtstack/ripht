<?php

// Fixture for the tracer. Shaped so the tree has properties worth asserting
// rather than merely being non-empty.

// A namespace the include pattern will NOT match, so "only selected functions
// appear" is a real assertion. An earlier version declared this inside
// `Traced` while claiming otherwise, which made that check vacuous — the
// function matched, appeared in the tree, and the test passed anyway.
namespace Other;

function untraced_helper(int $n): int
{
    return $n * 2;
}

namespace Traced;

class Inner
{
    // Called from two different parents, so a name-keyed tracer would collapse
    // these into one node and the nesting assertions would not notice.
    public function leaf(int $n): int
    {
        $total = 0;
        for ($i = 0; $i < 50; $i++) {
            $total += $i * $n;
        }

        return $total;
    }
}

class Middle
{
    public function __construct(private Inner $inner)
    {
    }

    public function run(int $n): int
    {
        return $this->inner->leaf($n) + $this->inner->leaf($n + 1);
    }
}

class Outer
{
    public function handle(): int
    {
        $middle = new Middle(new Inner());

        return $middle->run(1) + $middle->run(2);
    }
}

$outer = new Outer();
$total = $outer->handle() + \Other\untraced_helper(3);

echo 'traced ok total=', $total, "\n";
