<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Examples\WorkerPool\Multiplier;
use Ripht\Examples\WorkerPool\ScaleJob;
use Ripht\Examples\WorkerPool\WorkerEnv;
use Ripht\Registry;

/**
 * The worker app's boot file, evaluated once in the root and once in every child. Its
 * registry is the far allowlist: `ScaleJob` crosses, `ForbiddenJob` is left out on purpose.
 * Its env builds a fresh `WorkerEnv` from the config slice, a pure function of the `Boot`.
 */
$registry = new Registry();
$registry->declare(ScaleJob::class);

return new App(
    registry: $registry,
    env: static function (Boot $boot, ?array $crossed): WorkerEnv {
        $factor = $boot->config['factor'] ?? 10;

        return new WorkerEnv(new Multiplier(is_int($factor) ? $factor : 10));
    },
);
