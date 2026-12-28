<?php

declare(strict_types=1);

namespace LazyFiberTrace;

use Fiber;
use function ripht_trace_test_begin, ripht_trace_test_fail_stack, ripht_trace_test_finish;

function parent_call(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'parent';
}

function child_call(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'child';
}

$session = ripht_trace_test_begin();
parent_call();

ripht_trace_test_fail_stack();
$failed = new Fiber(child_call(...));
$failed->start();
unset($failed);

$successful = new Fiber(child_call(...));
$successful->start();
unset($successful);

echo 'cleanup=' . ripht_trace_test_finish($session) . "\n";
