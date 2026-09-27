<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * The entry point: boot the scheduler, create the root Context, run `$main` as the
 * root fiber, and drive to completion. The concrete runtime also offers a
 * deterministic construction (virtual time + controllable ordering) for
 * reproducible consumer tests (see SURFACE.md).
 */
interface Runtime
{
    /**
     * @param callable(Context $root): mixed $main
     * @return mixed the root fiber's return value
     */
    public function run(callable $main): mixed;
}
