<?php

declare(strict_types=1);

use Ripht\App;
use Ripht\Boot;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\AppEnv;
use Ripht\Fixtures\Boom;
use Ripht\Fixtures\CrossedPoint;
use Ripht\Fixtures\CrossesAgain;
use Ripht\Fixtures\Doubler;
use Ripht\Fixtures\MarksShutdown;
use Ripht\Fixtures\Multiplier;
use Ripht\Fixtures\NeedsDoubler;
use Ripht\Fixtures\NeedsMultiplier;
use Ripht\Fixtures\Note;
use Ripht\Fixtures\ReadsNote;
use Ripht\Fixtures\ReportsProbe;
use Ripht\Fixtures\SlowAdder;
use Ripht\Fixtures\SlowPidWriter;
use Ripht\Registry;

/**
 * The fixture app. Its registry allows the cross-process units; `Unlisted` is left out on
 * purpose, to prove the far-side refusal. Its env is a pure function of the `Boot` and the
 * crossed overrides: the multiplier's factor comes from the config slice, and a crossed
 * `Note` is merged in.
 */
$registry = new Registry();
$registry->declare(Adder::class);
$registry->declare(CrossesAgain::class);
$registry->declare(CrossedPoint::class);
$registry->declare(Boom::class);
$registry->declare(SlowAdder::class);
$registry->declare(NeedsDoubler::class);
$registry->declare(NeedsMultiplier::class);
$registry->declare(ReadsNote::class);
$registry->declare(Note::class);
$registry->declare(SlowPidWriter::class);
$registry->declare(ReportsProbe::class);
$registry->declare(MarksShutdown::class);

return new App(
    registry: $registry,
    env: static function (Boot $boot, ?array $crossed): AppEnv {
        $factor = $boot->config['factor'] ?? 10;
        $note = null;
        foreach ($crossed ?? [] as $override) {
            if ($override instanceof Note) {
                $note = $override;
            }
        }

        return new AppEnv(new Doubler(), new Multiplier(is_int($factor) ? $factor : 10), $note);
    },
);
