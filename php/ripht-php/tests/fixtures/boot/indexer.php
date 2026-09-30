<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\BootLog;
use Ripht\Fixtures\ReportsBootLog;
use Ripht\Fixtures\ReportsConfig;
use Ripht\Registry;

/**
 * A second app beside `counted.php`. Its registry leaves out `Adder`, so a unit only
 * `counted.php` declares is refused when it crosses into this app.
 */
BootLog::record('indexer');

$registry = new Registry();
$registry->declare(ReportsBootLog::class);
$registry->declare(ReportsConfig::class);

return new App(
    registry: $registry,
    env: static fn (Boot $boot, ?array $crossed): Boot => $boot,
);
