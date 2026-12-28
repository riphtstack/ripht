<?php

declare(strict_types=1);

/**
 * A recorded call nested *beneath* an unrecorded one.
 *
 * The tracer records a frame only if it can intern the function's name. When
 * that fails — the name table is full — the frame still runs, and anything it
 * calls may well be a function already interned, which records fine. Its parent
 * is then a frame that has no node.
 *
 * Reading the parent straight off the frame stack would make such a node a
 * root at non-zero depth, which is not a tree: `depth === parent.depth + 1`
 * fails, and a consumer walking from the roots sees a fragment floating in the
 * middle.
 *
 * The cycle A -> B -> C -> A is what forces the shape. C is reached last, so it
 * is the one that loses the interning race, and the A beneath it is already
 * interned and records.
 */

// A root at non-zero depth is not a tree: reading the parent straight from the frame stack breaks nesting.
namespace Traced;

class A
{
    public function top(int $n): int
    {
        return $n > 0 ? (new B())->mid($n) : 0;
    }
}

class B
{
    public function mid(int $n): int
    {
        return (new C())->gap($n);
    }
}

class C
{
    public function gap(int $n): int
    {
        return (new A())->top($n - 1);
    }
}

echo 'gap ok ', (new A())->top(2), "\n";
