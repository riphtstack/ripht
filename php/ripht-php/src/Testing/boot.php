<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Registry;
use Ripht\Testing\Probe;

/** The app `Apps::assertReproducible` spawns: it allows the probe and carries no env. */
$registry = new Registry();
$registry->declare(Probe::class);

return new App(
    registry: $registry,
    env: static fn (Boot $boot, ?array $crossed): null => null,
);
