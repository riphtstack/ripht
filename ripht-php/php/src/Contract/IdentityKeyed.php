<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * Opt-in: a Projectable supplies its own idempotency key instead of the derived
 * one. The key MUST be minted at construction and independent of any outcome
 * (the default — hash of class + ctor args — already honors this).
 */
interface IdentityKeyed
{
    public function identityKey(): string;
}
