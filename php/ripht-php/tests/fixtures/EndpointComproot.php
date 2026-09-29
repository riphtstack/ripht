<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Comproot;
use Ripht\Contract\RegistryProvider;
use Ripht\Fork\ReproducingFacts;
use Ripht\Registry;

/**
 * The composition root for the endpoint-registry stage. Its Registry allows exactly one
 * far unit, {@see OpensEndpoint}, which needs no Env, so the far Env it builds is `null`.
 */
class EndpointComproot implements Comproot, RegistryProvider
{
    public function __invoke(ReproducingFacts $facts, mixed $crossed = null): mixed
    {
        return null;
    }

    public function registry(): Registry
    {
        $registry = new Registry();
        $registry->declare(OpensEndpoint::class);

        return $registry;
    }
}
