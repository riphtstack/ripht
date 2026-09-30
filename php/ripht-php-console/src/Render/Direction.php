<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/** Which way a {@see Layout}'s panes run. Mirrors the Rust engine's `Direction`; backed by its wire token. */
enum Direction: string
{
    /** Side by side. */
    case Row = 'row';
    /** Stacked. */
    case Column = 'column';
}
