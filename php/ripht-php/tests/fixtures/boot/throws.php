<?php

declare(strict_types=1);

use Ripht\Fixtures\BootLog;

/** Throws while it is evaluated; the loader must never evaluate it a second time. */
BootLog::record('throws');

throw new \RuntimeException('boot exploded');
