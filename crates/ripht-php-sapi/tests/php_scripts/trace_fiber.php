<?php

declare(strict_types=1);

namespace FiberTrace;

use Fiber;

function lane_child(): void
{
    Fiber::suspend();
}

function lane_after(): void
{
    echo "after\n";
}

function lane_root(): void
{
    lane_child();
    lane_after();
}

function main_between(): void
{
    echo "between\n";
}

function root(): void
{
    $fiber = new Fiber(lane_root(...));
    $fiber->start();
    main_between();
    $fiber->resume();
}

root();
