<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

/**
 * Where a console session draws, fixed once in the config frame: in place below the cursor
 * (`Inline`, the last frame stays in the scrollback) or on the alternate screen (`Alt`, the original
 * screen comes back on close). Mirrors the Rust handler's `session::Mode`; `->value` is the token the
 * config frame carries.
 */
enum SessionMode: string
{
    case Inline = 'inline';
    case Alt = 'alt';
}
