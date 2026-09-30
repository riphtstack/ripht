<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Registry;

/** Its env reads the clock, so two processes build different env values from one `Boot`. */
return new App(
    registry: new Registry(),
    env: static fn (Boot $boot, ?array $crossed): array => ['label' => 'clocked', 'at' => hrtime(true)],
);
