<?php

/**
 * A named class whose constructor calls exit(3) from inside the native's open
 * call, while another exception is pending: the exit must stand, with its
 * status, the pending exception is released once, and nothing after it runs.
 */

declare(strict_types=1);

namespace App {
    final class Exits extends \RuntimeException
    {
        public function __construct(string $message = '', int $code = 0)
        {
            exit(3);
        }

        /** Never runs: the constructor did not complete. */
        public function __destruct()
        {
            throw new \LogicException('destructor ran');
        }
    }
}

namespace {
    echo "before\n";

    try {
        ripht_throw_kind('pending_exit');
    } catch (\Throwable $thrown) {
        echo 'caught ', $thrown::class, ': ', $thrown->getMessage(), "\n";
    }

    echo "unreachable\n";
}
