<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/**
 * Which way a table column's cells line up. Numbers read wrong ragged, so a count or a
 * size calls for `End` and everything else takes `Start`. Mirrors the Rust engine's `Align`.
 */
enum Align
{
    case Start;
    case End;
}
