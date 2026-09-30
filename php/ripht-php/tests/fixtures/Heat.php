<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/** A string-backed enum a unit returns, to prove a case crosses back as its backing value. */
enum Heat: string
{
    case Hot = 'h';
}
