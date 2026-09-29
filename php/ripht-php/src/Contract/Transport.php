<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * A cancellable remote request over the reactor (on `ripht_net_connect`). The
 * calling fiber parks until the response arrives; the ambient context deadline
 * cancels an in-flight connect/read (client-abort). Framework-agnostic — an HTTP
 * client, a classification API, or any remote call rides it.
 */
interface Transport
{
    /**
     * @param array<string,mixed> $request
     * @return array<string,mixed> the raw response
     */
    public function request(array $request): array;
}
