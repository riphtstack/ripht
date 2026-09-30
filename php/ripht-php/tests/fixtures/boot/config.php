<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\ConfigEnv;
use Ripht\Fixtures\ReportsFacts;
use Ripht\Fixtures\ReportsSecretEnv;
use Ripht\Registry;

/**
 * The config app. Its env keeps the exact `Boot` it received plus a config-derived label,
 * so a stage can compare the root's `Boot` with a crossing's field for field.
 */
$registry = new Registry();
$registry->declare(ReportsFacts::class);
$registry->declare(ReportsSecretEnv::class);

return new App(
    registry: $registry,
    env: static function (Boot $boot, ?array $crossed): ConfigEnv {
        $label = $boot->config['label'] ?? 'unset';

        return new ConfigEnv($boot, is_string($label) ? $label : 'unset');
    },
);
