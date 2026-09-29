<?php

declare(strict_types=1);

namespace Ripht\Contract;

use Ripht\Registry;

/**
 * The far-side allowlist source. A fresh fork child has no parent heap, so the
 * `Registry` that gates rehydration cannot be inherited — it must be REBUILT in the
 * child. A `Comproot` that also implements this rebuilds it: the child-boot resolves
 * the comproot class-string, instantiates it, and reads its `Registry` here BEFORE
 * rehydrating any wire (allowlist-before-instantiate). This is why the contract says
 * the crossed/`Runnable` allowlist "lives in the Registry the comproot rebuilds,
 * known only after the child's comproot runs".
 *
 * A comproot that does NOT implement this yields an empty `Registry` far-side, so
 * nothing rehydrates and every crossing is `Refused` — a safe closed default. The
 * method MUST be pure (same allowlist every time), like the comproot itself.
 */
interface RegistryProvider
{
    public function registry(): Registry;
}
