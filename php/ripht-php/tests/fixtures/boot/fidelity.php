<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\Boom;
use Ripht\Fixtures\EchoesFloat;
use Ripht\Fixtures\ReturnsSample;
use Ripht\Registry;

/**
 * The crossing-fidelity app: it declares the units whose replies a deterministic and a
 * real crossing must return identically. `Adder` is left out, to prove the far-side
 * refusal. Its env is empty.
 */
$registry = new Registry();
$registry->declare(ReturnsSample::class);
$registry->declare(EchoesFloat::class);
$registry->declare(Boom::class);

return new App(
    registry: $registry,
    env: static fn (Boot $boot, ?array $crossed): array => [],
);
