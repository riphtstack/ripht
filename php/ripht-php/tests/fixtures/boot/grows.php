<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\GrowingCache;
use Ripht\Registry;

/** Its env appends to a static list on every build: equal values, growing state. */
return new App(
    registry: new Registry(),
    env: static function (Boot $boot, ?array $crossed): string {
        GrowingCache::$seen[] = $boot->cwd;

        return 'env';
    },
);
