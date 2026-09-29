<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Comproot;
use Ripht\Contract\RegistryProvider;
use Ripht\Fork\ReproducingFacts;
use Ripht\Registry;

/**
 * The app composition root, re-located and re-run in every fresh child. It is a PURE
 * function of `(ReproducingFacts, crossed)`: it reads the passed config snapshot for
 * the multiplier's factor and merges any crossed `Note` — no ambient reads. It also
 * provides the far Registry (the allowlist), which the child rebuilds by instantiating
 * this class.
 */
final class AppComproot implements Comproot, RegistryProvider
{
    public function __invoke(ReproducingFacts $facts, mixed $crossed = null): mixed
    {
        $factor = $facts->config['factor'] ?? 10;
        $note = null;
        if (is_array($crossed)) {
            foreach ($crossed as $override) {
                if ($override instanceof Note) {
                    $note = $override;
                }
            }
        }

        return new AppEnv(new Doubler(), new Multiplier(is_int($factor) ? $factor : 10), $note);
    }

    public function registry(): Registry
    {
        $registry = new Registry();
        $registry->declare(Adder::class);
        $registry->declare(Boom::class);
        $registry->declare(SlowAdder::class);
        $registry->declare(NeedsDoubler::class);
        $registry->declare(NeedsMultiplier::class);
        $registry->declare(ReadsNote::class);
        $registry->declare(Note::class);
        $registry->declare(SlowPidWriter::class);
        $registry->declare(ReportsProbe::class);
        /** Unlisted is intentionally NOT declared — it proves the child-side refusal. */

        return $registry;
    }
}
