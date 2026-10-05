<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\ReportsWall;
use Ripht\Registry;

/** The app an in-process deterministic crossing boots to read the wall clock. */
$registry = new Registry();
$registry->declare(ReportsWall::class);

return new App(registry: $registry, env: static fn (Boot $boot, ?array $crossed): Boot => $boot);
