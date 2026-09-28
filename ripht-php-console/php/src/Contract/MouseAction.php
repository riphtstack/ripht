<?php

declare(strict_types=1);

namespace Ripht\Console\Contract;

/** What the mouse did in a {@see MouseEvent}: a button transition, a drag, or a bare move. */
enum MouseAction
{
    case Press;
    case Release;
    case Drag;
    case Move;
}
