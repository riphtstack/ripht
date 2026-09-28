<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Fork\ReproducingFacts;

/**
 * A far Env that keeps the exact `ReproducingFacts` its comproot received, plus a
 * config-derived `label`. The retained facts let a test prove the root-boot facts and the
 * fork-crossing facts are identical; the label proves a config-snapshot value reaches the
 * typed Env. `of()` binds it from the scope's carried value at the dispatch boundary,
 * exactly as production consumers unwrap their Env.
 */
final readonly class ConfigEnv
{
    public function __construct(
        public ReproducingFacts $facts,
        public string $label,
    ) {}

    public static function of(Context $context): self
    {
        $carried = $context->carried();

        return $carried instanceof self
            ? $carried
            : throw MissingEnv::notEstablished();
    }
}
