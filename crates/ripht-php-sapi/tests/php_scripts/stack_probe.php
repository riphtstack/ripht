<?php

declare(strict_types=1);

/**
 * Unbounded recursion. On a healthy engine the stack-limit detector stops
 * this with a fatal error; if the detector's bounds are stale (for example
 * captured on a thread that has exited), this crashes the process instead.
 * Proves engine-thread migration keeps stack detection accurate.
 */
function descend(int $n): int
{
    return descend($n + 1);
}

descend(0);

echo "unreachable";
