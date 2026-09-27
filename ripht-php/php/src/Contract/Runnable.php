<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * A Projectable that can be EXECUTED — the unit of cross-process work. Because it
 * must serialize to cross a fork, it is a Projectable (ctor-args-by-name), not a
 * closure; `Context::runProcess` rehydrates it far-side and invokes it with a
 * far-side context. General: any PHP app wanting process isolation runs one
 * (Worker/Job in a framework; a plain app's isolated task). Knows nothing about
 * outcome models — a return is `Completed`, a throw is `Threw`.
 */
interface Runnable extends Projectable
{
    public function __invoke(Context $context): mixed;
}
