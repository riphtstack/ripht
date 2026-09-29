<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Comproot;
use Ripht\Contract\RegistryProvider;
use Ripht\Fork\ReproducingFacts;
use Ripht\Registry;

/**
 * A composition root for the config root-boot stage: a PURE function of
 * `(ReproducingFacts, crossed)` that builds a `ConfigEnv` carrying both the received facts
 * and a config-derived label. Because the SAME `FactsBuilder` feeds it at root and at a
 * fork crossing, the facts it captures are identical on both paths. It provides the far
 * allowlist (its Registry) so `ReportsFacts` can cross and return the facts it saw, and
 * `ReportsSecretEnv` can cross and report the environment keys a fork child sees.
 */
final class ConfigComproot implements Comproot, RegistryProvider
{
    public function __invoke(ReproducingFacts $facts, mixed $crossed = null): mixed
    {
        $label = $facts->config['label'] ?? 'unset';

        return new ConfigEnv($facts, is_string($label) ? $label : 'unset');
    }

    public function registry(): Registry
    {
        $registry = new Registry();
        $registry->declare(ReportsFacts::class);
        $registry->declare(ReportsSecretEnv::class);

        return $registry;
    }
}
