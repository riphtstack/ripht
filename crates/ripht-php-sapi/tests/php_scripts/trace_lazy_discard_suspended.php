<?php

declare(strict_types=1);

namespace LazyFiberTrace;

use Fiber;
use function ripht_trace_test_begin, ripht_trace_test_discard, ripht_trace_test_fail_ancestor, ripht_trace_test_finish;

function parent_call(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'parent';
}

function old_before_suspend(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'old-before';
}

function old_after_resume(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'old-after';
}

function next_parent(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'next-parent';
}

function next_child(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'next-child';
}

$session = ripht_trace_test_begin();
parent_call();
ripht_trace_test_fail_ancestor();
$old = new Fiber(static function (): void {
    old_before_suspend();
    Fiber::suspend();
    old_after_resume();
});
$old->start();

echo 'discard=' . ripht_trace_test_discard($session) . "\n";

$nextSession = ripht_trace_test_begin();
next_parent();
$old->resume();
unset($old);
$next = new Fiber(next_child(...));
$next->start();
unset($next);

echo 'next=' . ripht_trace_test_finish($nextSession) . "\n";
