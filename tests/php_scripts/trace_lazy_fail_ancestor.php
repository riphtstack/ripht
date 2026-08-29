<?php

namespace LazyFiberTrace;

function parent_call(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'parent';
}

function child_call(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'child';
}

$session = \ripht_trace_test_begin();
parent_call();
\ripht_trace_test_fail_ancestor();
$child = new \Fiber(child_call(...));
$child->start();
unset($child);

echo 'fail-ancestor=' . \ripht_trace_test_finish($session) . "\n";
