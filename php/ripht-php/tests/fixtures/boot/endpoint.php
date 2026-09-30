<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\OpensEndpoint;
use Ripht\Registry;

/** Allows exactly one far unit, `OpensEndpoint`, which needs no env. */
$registry = new Registry();
$registry->declare(OpensEndpoint::class);

return new App(
    registry: $registry,
    env: static fn (Boot $boot, ?array $crossed): null => null,
);
