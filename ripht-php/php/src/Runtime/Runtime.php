<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Contract\Context as ContextContract;
use Ripht\Contract\Runtime as RuntimeContract;

/**
 * The entry point: boot the Scheduler, make the root Context, run `$main` as the
 * root fiber, drive to completion, return its value. `Runtime::deterministic()`
 * gives the virtual-time construction for reproducible tests.
 */
final class Runtime implements RuntimeContract
{
    public function __construct(private readonly bool $deterministic = false) {}

    public static function deterministic(): self
    {
        return new self(true);
    }

    public function run(callable $main): mixed
    {
        $scheduler = new Scheduler($this->deterministic);
        $root = new Context($scheduler, null, null);
        $result = null;

        $fiber = new \Fiber(function () use ($main, $root, $scheduler, &$result): void {
            $current = \Fiber::getCurrent();
            if ($current !== null) {
                $scheduler->bindContext($current, $root); // so main's own parks are cancellable
            }
            $result = $main($root);
            $root->join(); // structured: the root awaits every child main spawned
        });
        $scheduler->enqueue($fiber);
        $scheduler->run();

        return $result;
    }
}
