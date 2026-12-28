<?php

declare(strict_types=1);

// The calls go A, B, C, A. With a name table of two names, C is not recorded,
// and the second A runs beneath it.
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
