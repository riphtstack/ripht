<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/** Which way a {@see Size} measures a pane: by share, by exact extent, or by its content. */
enum SizeKind
{
    /** A share of the room left after the fixed and fitting panes. */
    case Grow;
    /** Exactly a number of columns (in a row) or lines (in a column). */
    case Fixed;
    /** As much room as the pane's content takes, giving way when the layout is short of room. */
    case Fit;
}
