<?php

declare(strict_types=1);

namespace LazyFiberTrace;

use Fiber;
use function ripht_trace_test_begin, ripht_trace_test_fail_ancestor, ripht_trace_test_fail_stack, ripht_trace_test_finish;

function parent_call(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'parent';
}

function child_one(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'one';
}

function child_two(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'two';
}

function child_three(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'three';
}

function run_failed_fiber(string $label, callable $fail): void
{
    $session = ripht_trace_test_begin();
    parent_call();
    $fail();

    $child = new Fiber(static function (): void {
        child_one();
        child_two();
        child_three();
    });
    $child->start();
    unset($child);

    echo $label . '=' . ripht_trace_test_finish($session) . "\n";
}

run_failed_fiber('repeat-stack', ripht_trace_test_fail_stack(...));
run_failed_fiber('repeat-ancestor', ripht_trace_test_fail_ancestor(...));
