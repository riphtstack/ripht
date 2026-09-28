<?php

declare(strict_types=1);

namespace Ripht\Console\Contract;

/** Which button (or wheel direction) a {@see MouseEvent} carries. */
enum MouseButton
{
    case Left;
    case Middle;
    case Right;
    case WheelUp;
    case WheelDown;
}
