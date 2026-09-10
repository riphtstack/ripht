<?php

namespace LazyFiberTrace;

function parent_call(): void
{
    $GLOBALS['lazy_fiber_probe'] = 'stranded';
}

$session = \ripht_trace_test_begin();
parent_call();

echo $session > 0 ? "stranded\n" : "refused\n";
