<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Examples\ConfigResolution\AppSettings;
use Ripht\Registry;

/**
 * The example app's boot file. Its env types the already-resolved config slice into an
 * `AppSettings`: the resolver ran host-side before the Runtime booted, so the env only
 * reads the slice as data, never a file, an env var, or a clock.
 */
return new App(
    registry: new Registry(),
    env: static fn (Boot $boot, ?array $crossed): AppSettings => AppSettings::fromConfig($boot->config),
);
