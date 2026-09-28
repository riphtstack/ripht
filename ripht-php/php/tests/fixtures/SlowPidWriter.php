<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Time;

/**
 * Records its own pid to a file the parent can read, then sleeps far longer than the
 * parent's deadline. The parent's deadline must fire first, SIGKILL this child, and
 * reap it — so this far-side sleep never runs to completion (the C8 cancel-cleanup
 * guarantee, now over a fresh re-exec'd sibling rather than a COW fork).
 */
final readonly class SlowPidWriter implements Runnable
{
    public function __construct(
        public string $pidFile,
    ) {}

    public function __invoke(Context $context): int
    {
        file_put_contents($this->pidFile, (string) (getmypid() ?: 0));
        Time::sleep(3.0);

        return 1;
    }
}
