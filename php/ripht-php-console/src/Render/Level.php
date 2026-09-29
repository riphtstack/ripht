<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/** How a heading sits on the page. Mirrors the Rust engine's `Level`; backed by the wire token. */
enum Level: string
{
    /** The one line naming what ran. */
    case Title = 'title';
    /** A named group inside it. */
    case Section = 'section';
}
