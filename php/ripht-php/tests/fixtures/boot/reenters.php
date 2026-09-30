<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\BootLog;
use Ripht\Registry;
use Ripht\Runtime\BootFile;

/**
 * Loads itself while it is being evaluated.
 *
 * @var Boot $boot
 */
BootLog::record('reenters');
BootFile::load(__FILE__, $boot);

return new App(
    registry: new Registry(),
    env: static fn (Boot $boot, ?array $crossed): null => null,
);
