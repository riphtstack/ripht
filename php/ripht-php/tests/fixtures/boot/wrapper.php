<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;

/**
 * A boot file owned by a host library rather than the app: it reads the app's own boot file
 * from its config slice, requires it, and returns the `App` that file builds.
 *
 * @var Boot $boot
 */
$target = $boot->config['target'] ?? null;
if (!is_string($target)) {
    throw new \LogicException('the wrapper boot file needs a target path in its config');
}
$app = require $target;

return $app instanceof App ? $app : throw new \LogicException('the target boot file did not return an App');
