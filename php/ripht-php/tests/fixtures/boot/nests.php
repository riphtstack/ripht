<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\BootLog;
use Ripht\Fixtures\CrossesInto;
use Ripht\Fixtures\Holds;
use Ripht\Fixtures\ReportsChild;
use Ripht\Registry;

/**
 * The app a child declares and crosses again from. Its env is the `Boot` itself, and it
 * records each env call under `nests:env`, so a far unit can report how often its process
 * ran the env.
 */
$registry = new Registry();
$registry->declare(Adder::class);
$registry->declare(CrossesInto::class);
$registry->declare(Holds::class);
$registry->declare(ReportsChild::class);

return new App(
    registry: $registry,
    env: static function (Boot $boot, ?array $crossed): Boot {
        BootLog::record('nests:env');

        return $boot;
    },
);
