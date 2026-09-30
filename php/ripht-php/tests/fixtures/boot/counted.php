<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\BootLog;
use Ripht\Fixtures\ReportsBootLog;
use Ripht\Fixtures\ReportsConfig;
use Ripht\Registry;

/**
 * Records each evaluation in `BootLog`, so a stage can count them. Its env is the `Boot`
 * itself, which lets `ReportsConfig` read the config slice the app received.
 */
BootLog::record('counted');

$registry = new Registry();
$registry->declare(Adder::class);
$registry->declare(ReportsBootLog::class);
$registry->declare(ReportsConfig::class);

return new App(
    registry: $registry,
    env: static fn (Boot $boot, ?array $crossed): Boot => $boot,
);
