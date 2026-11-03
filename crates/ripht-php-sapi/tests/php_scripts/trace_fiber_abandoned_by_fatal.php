<?php

namespace LazyFiberTrace;

ini_set('memory_limit', '8M');

$session = \ripht_trace_test_begin();
$suspended = new \Fiber(static function (): void {
    \Fiber::suspend();
});
$suspended->start();
echo "suspended\n";

$exhausting = new \Fiber(static function (): void {
    $chunks = [];
    while (true) {
        $chunks[] = str_repeat('x', 1 << 16);
    }
});
$exhausting->start();
