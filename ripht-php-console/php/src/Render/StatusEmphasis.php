<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/**
 * How far a status tone reaches into the line. Most statuses need only a colored marker;
 * dense diagnostic streams also color the location that identifies each record, leaving
 * its code and message quieter. Mirrors the Rust engine's `StatusEmphasis`.
 */
enum StatusEmphasis
{
    /** Color only the leading marker. */
    case Marker;
    /** Color the subject that identifies the record as well. */
    case Subject;
}
