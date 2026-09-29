<?php

declare(strict_types=1);

namespace Ripht\Fork;

/**
 * The REPRODUCING tier of a fork's host facts — everything that is IDENTICAL in
 * the parent and in a freshly-spawned child by construction. This is the ONLY
 * thing a `Comproot` receives, and the separation is the guarantee: because the
 * comproot's signature cannot name the identity tier (pid, role, the transport
 * fd — held by the fork machinery, never passed here), it physically cannot read
 * process identity, so base `Env` reconstruction stays deterministic across the
 * fork. A comproot that read identity would make base `Env` diverge parent→child
 * and break the whole re-run guarantee.
 *
 * A local fork inherits all of these unchanged (the child is the SAME binary
 * re-exec'd, same cwd, same app env with the fork-reserved vars already stripped).
 * A future remote spawn revisits `os`/`arch`; local is identical.
 *
 * INVARIANT: the locally-derived fields (`envVars`, `cwd`, `os`, `arch`,
 * `buildFingerprint`) are reproducing ONLY because they are immutable from
 * root-boot onward — the `#8` seal-after-boot principle. An app that mutates them
 * after boot (a `putenv()`, a `chdir()`) makes the child's fork-time-derived base
 * diverge from the parent's boot-time base, which breaks fork determinism. `config`
 * is captured at root instead of derived precisely because it is disk-read and not
 * covered by that immutability.
 *
 * `$config` is the load-bearing one for a real app: since the comproot is
 * side-effect-free it CANNOT read a config file, so the host-materialized
 * configuration is injected here for it to consume purely. The determinism
 * requirement is strict — this config is captured at ROOT boot and reproduced in
 * the child as DATA, NEVER re-read from disk in the child. Re-reading would let a
 * file that changed between root-boot and fork make base `Env` diverge, breaking
 * the deterministic re-run guarantee.
 *
 * This type gate excludes the IDENTITY tier structurally (the comproot's signature
 * cannot name pid/role). It does NOT by itself make the comproot side-effect-free
 * or deterministic — a separate static gate (no I/O, globals, clock, or random)
 * enforces that; the two compose.
 */
final readonly class ReproducingFacts
{
    /**
     * @param array<string, string> $envVars application environment, with the
     *        fork-reserved transport/child-mode vars already removed — the comproot
     *        cannot see them even here
     * @param array<string, mixed> $config host-materialized configuration, captured
     *        at root boot and reproduced in the child (never re-read from disk)
     */
    public function __construct(
        public string $buildFingerprint,
        public string $cwd,
        public array $envVars,
        public array $config,
        public string $appRoot,
        public string $os,
        public string $arch,
    ) {}
}
