<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/** How a heading sits on the page. Mirrors the Rust engine's `Level`. */
enum Level
{
    /** The one line naming what ran. */
    case Title;
    /** A named group inside it. */
    case Section;
}
