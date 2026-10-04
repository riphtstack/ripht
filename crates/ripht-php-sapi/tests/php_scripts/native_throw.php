<?php

// Every refusal a throwing native makes, as [class, message, code] triples.
//
// strict_types matters only for user functions; an internal function's
// arguments arrive untouched either way, so the native's own type check is
// the one that fires.

declare(strict_types=1);

namespace App {
    /** Constructed with (message, code); the promoted property proves the constructor ran. */
    final class QuotaExceeded extends \RuntimeException
    {
        public function __construct(string $message, int $code, public readonly string $tag = 'constructed')
        {
            parent::__construct($message, $code);
        }
    }

    abstract class AbstractFailure extends \RuntimeException {}

    /** Its constructor cannot take (string $message, int $code). */
    final class Tagged extends \RuntimeException
    {
        public function __construct(public readonly string $tag)
        {
            parent::__construct('tagged');
        }
    }

    final class Hidden extends \RuntimeException
    {
        private function __construct(string $message = '', int $code = 0)
        {
            parent::__construct($message, $code);
        }
    }

    /** Tries to suspend its fiber from inside the native's open call. */
    final class Suspends extends \RuntimeException
    {
        public function __construct(string $message = '', int $code = 0)
        {
            \Fiber::suspend('escaped');
            parent::__construct($message, $code);
        }
    }

    /** Its constructor throws; `new` would never run its destructor. */
    final class ExplodesWithDestructor extends \RuntimeException
    {
        public function __construct(string $message = '', int $code = 0)
        {
            throw new \LogicException('constructor refused');
        }

        public function __destruct()
        {
            $GLOBALS['destructed'][] = 'ran';
            if (\Fiber::getCurrent() !== null) {
                \Fiber::suspend('from-destructor');
            }
        }
    }

    /** Building it autoloads `LazyDefault`, whose autoloader suspends. */
    final class AutoloadsDefault extends \RuntimeException
    {
        public string $lazy = LazyDefault::VALUE;
    }

    /** Exits the request from inside the native's open call. */
    final class Exits extends \RuntimeException
    {
        public function __construct(string $message = '', int $code = 0)
        {
            exit(3);
        }
    }

    final class Explodes extends \RuntimeException
    {
        public function __construct(string $message = '', int $code = 0)
        {
            throw new \LogicException('constructor refused');
        }
    }
}

namespace {
    /** @return list<mixed>|string */
    function thrown(callable $call): array|string
    {
        try {
            $call();
        } catch (\Throwable $thrown) {
            $previous = $thrown->getPrevious();

            return array_filter([
                $thrown::class,
                $thrown->getMessage(),
                $thrown->getCode(),
                $previous === null ? null : [$previous::class, $previous->getMessage()],
            ], static fn (mixed $part): bool => $part !== null);
        }

        return 'nothing thrown';
    }

    $results = [
        'fits' => ripht_throw_slot('ab', 2),
        'too_long' => ripht_throw_slot('abc', 2),
        'limit_type' => thrown(static fn () => ripht_throw_slot('ab', 'two')),
        'key_type' => thrown(static fn () => ripht_throw_slot(true, 2)),
        'limit_value' => thrown(static fn () => ripht_throw_slot('ab', 0)),
        'count' => thrown(static fn () => ripht_throw_slot('ab')),
        'type' => thrown(static fn () => ripht_throw_kind('type')),
        'value' => thrown(static fn () => ripht_throw_kind('value')),
        'error' => thrown(static fn () => ripht_throw_kind('error')),
        'named_builtin' => thrown(static fn () => ripht_throw_kind('class', 'RuntimeException')),
        'named_leading_slash' => thrown(static fn () => ripht_throw_kind('class', '\RuntimeException')),
        'named_missing' => thrown(static fn () => ripht_throw_kind('class', 'No\Such')),
        'named_interface' => thrown(static fn () => ripht_throw_kind('class', 'Throwable')),
        'named_abstract' => thrown(static fn () => ripht_throw_kind('class', 'App\AbstractFailure')),
        'named_incompatible' => thrown(static fn () => ripht_throw_kind('class', 'App\Tagged')),
        'named_constructor_throws' => thrown(static fn () => ripht_throw_kind('class', 'App\Explodes')),
        'named_private' => thrown(static fn () => ripht_throw_kind('class', 'App\Hidden')),
        'missing_optional' => thrown(static fn () => ripht_throw_kind('class')),
        'missing_required' => thrown(static fn () => ripht_throw_kind()),
        'panic' => thrown(static fn () => ripht_throw_kind('panic')),
        'unwritable' => thrown(static fn () => ripht_throw_kind('unwritable')),
        'pending' => thrown(static fn () => ripht_throw_kind('pending')),
        'pending_class' => thrown(static fn () => ripht_throw_kind('pending_class')),
    ];

    $GLOBALS['destructed'] = [];
    $inFiber = static function (string $class): mixed {
        $fiber = new \Fiber(static fn () => thrown(static fn () => ripht_throw_kind('class', $class)));
        $suspended = $fiber->start();

        return $fiber->isTerminated() ? $fiber->getReturn() : ['suspended with', $suspended];
    };
    $results['named_destructor'] = $inFiber('App\ExplodesWithDestructor');
    $results['named_destructor_ran'] = $GLOBALS['destructed'];

    spl_autoload_register(static function (string $class): void {
        if ($class === 'App\LazyDefault') {
            \Fiber::suspend('from-autoloader');
            eval('namespace App; final class LazyDefault { public const VALUE = "lazy"; }');
        }
    });
    $results['named_autoload_suspends'] = $inFiber('App\AutoloadsDefault');

    $fiber = new \Fiber(static fn () => thrown(static fn () => ripht_throw_kind('class', 'App\Suspends')));
    $suspended = $fiber->start();
    $results['named_suspends'] = $fiber->isTerminated() ? $fiber->getReturn() : ['suspended with', $suspended];

    try {
        ripht_throw_kind('class', 'App\QuotaExceeded');
    } catch (\App\QuotaExceeded $thrown) {
        $results['named_user'] = [$thrown::class, $thrown->getMessage(), $thrown->getCode(), $thrown->tag];
    }

    foreach (['argument_type', 'argument_value', 'argument_count', 'missing', 'type', 'value', 'error', 'class', 'fallback'] as $variant) {
        $results["coded_{$variant}"] = thrown(static fn () => ripht_throw_coded($variant));
    }

    $results['after'] = ripht_throw_kind('still running');

    echo json_encode($results), "\n";

    // `exit()` is unwinding from here on: the native's exception must not
    // replace it, and nothing after this line runs.
    ripht_throw_kind('exit');
    echo "unreachable\n";
}
