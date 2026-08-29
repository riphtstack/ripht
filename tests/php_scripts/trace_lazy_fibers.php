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

function successful_child(): void
{
    $session = \ripht_trace_test_begin();
    parent_call();
    $child = new \Fiber(child_call(...));
    $child->start();
    unset($child);
    echo 'success=' . \ripht_trace_test_finish($session) . "\n";
}

function failed_child(string $label, callable $fail): void
{
    $session = \ripht_trace_test_begin();
    parent_call();
    $fail();
    $child = new \Fiber(child_call(...));
    $child->start();
    unset($child);
    echo $label . '=' . \ripht_trace_test_finish($session) . "\n";
}

successful_child();
failed_child('fail-stack', \ripht_trace_test_fail_stack(...));
failed_child('fail-ancestor', \ripht_trace_test_fail_ancestor(...));
