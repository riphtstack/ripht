<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\Adder;
use Ripht\Registry;

/** Loads cleanly; its env throws, so a crossing into it fails building the far env. */
$registry = new Registry();
$registry->declare(Adder::class);

return new App(
    registry: $registry,
    env: static fn (Boot $boot, ?array $crossed): never => throw new \RuntimeException('env exploded'),
);
