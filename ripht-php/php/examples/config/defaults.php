<?php

declare(strict_types=1);

/**
 * Layer 1 — hardcoded defaults, the lowest-precedence source. `${VAR}` placeholders are
 * left for the resolver's interpolation pass to fill from the env map.
 */

return [
    'app_name' => 'ripht-app',
    'db_dsn' => 'pgsql://${DB_HOST}:${DB_PORT}/app',
    'db_password' => 'unset',
    'cache_ttl' => 60,
    'log_level' => 'info',
];
