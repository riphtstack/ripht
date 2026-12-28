<?php

declare(strict_types=1);

namespace SessionTrace;

use Fiber;
use function ripht_trace_test_begin, ripht_trace_test_discard, ripht_trace_test_finish;

function one_enter(): void
{
    $GLOBALS['trace_session_probe'] = 'one_enter';
}

function one_after(): void
{
    $GLOBALS['trace_session_probe'] = 'one_after';
}

function two(): void
{
    $GLOBALS['trace_session_probe'] = 'two';
}

function first_root(): void
{
    $session = ripht_trace_test_begin();
    one_enter();
    Fiber::suspend();
    one_after();
    echo 'one=' . ripht_trace_test_finish($session) . "\n";
}

function second_root(): void
{
    $session = ripht_trace_test_begin();
    two();
    echo 'two=' . ripht_trace_test_finish($session) . "\n";
}

$first = new Fiber(first_root(...));
$first->start();

$second = new Fiber(second_root(...));
$second->start();

$first->resume();

$session = ripht_trace_test_begin();
$firstDiscard = ripht_trace_test_discard($session) === 'released' ? 'first' : 'unexpected';
$secondDiscard = ripht_trace_test_discard($session) === 'unknown' ? 'unknown' : 'unexpected';
echo "discard={$firstDiscard},{$secondDiscard}\n";
