<?php

declare(strict_types=1);

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Outcome\Completed;
use Ripht\Runtime\ClockRefused;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $condition, string $label) use (&$failures): void {
    if (!$condition) {
        $failures[] = $label;
    }
};

$exact = Runtime::deterministic()->run(static fn (Context $context): array => $context->parallel([
    static function (): void {
        Time::sleepNanoseconds(PHP_INT_MAX);
    },
]));
$assert(
    $exact[0] instanceof Completed && $exact[0]->durationNs === PHP_INT_MAX,
    'sleepNanoseconds preserves PHP_INT_MAX exactly',
);

$order = [];
Runtime::deterministic()->run(static function (Context $context) use (&$order): void {
    $context->parallel([
        static function () use (&$order): void {
            $order[] = 'before';
            Time::sleepNanoseconds(0);
            $order[] = 'after';
        },
        static function () use (&$order): void {
            $order[] = 'peer';
        },
    ]);
});
$assert($order === ['before', 'peer', 'after'], 'zero nanoseconds yields through the scheduler');

$negative = Runtime::deterministic()->run(static function (): ?\Throwable {
    try {
        Time::sleepNanoseconds(-1);
    } catch (\Throwable $error) {
        return $error;
    }

    return null;
});
$assert($negative instanceof ClockRefused, 'negative integer nanoseconds are refused');

$negativeFloatOrder = [];
Runtime::deterministic()->run(static function (Context $context) use (&$negativeFloatOrder): void {
    $context->parallel([
        static function () use (&$negativeFloatOrder): void {
            $negativeFloatOrder[] = 'before';
            Time::sleep(-1.0);
            $negativeFloatOrder[] = 'after';
        },
        static function () use (&$negativeFloatOrder): void {
            $negativeFloatOrder[] = 'peer';
        },
    ]);
});
$assert(
    $negativeFloatOrder === ['before', 'peer', 'after'],
    'the existing negative float sleep remains an immediate scheduled yield',
);

foreach ([NAN, INF, -INF, PHP_INT_MAX / 1_000_000_000] as $seconds) {
    $refused = Runtime::deterministic()->run(static function () use ($seconds): ?\Throwable {
        try {
            Time::sleep($seconds);
        } catch (\Throwable $error) {
            return $error;
        }

        return null;
    });
    $assert($refused instanceof ClockRefused, 'an unrepresentable float sleep is refused');
}

foreach ([NAN, INF, -INF, PHP_INT_MAX / 1_000_000_000] as $seconds) {
    $refused = Runtime::deterministic()->run(static function (Context $context) use ($seconds): ?\Throwable {
        try {
            $context->withDeadline($seconds);
        } catch (\Throwable $error) {
            return $error;
        }

        return null;
    });
    $assert($refused instanceof ClockRefused, 'an unrepresentable context deadline is refused');
}

$overflow = Runtime::deterministic()->run(static function (): ?\Throwable {
    Time::sleepNanoseconds(PHP_INT_MAX - 1);
    try {
        Time::sleepNanoseconds(2);
    } catch (\Throwable $error) {
        return $error;
    }

    return null;
});
$assert($overflow instanceof ClockRefused, 'an overflowing absolute timer is refused before parking');

$deadlineOverflow = Runtime::deterministic()->run(static function (Context $context): ?\Throwable {
    Time::sleepNanoseconds(PHP_INT_MAX - 1);
    try {
        $context->withDeadline(0.000_000_002);
    } catch (\Throwable $error) {
        return $error;
    }

    return null;
});
$assert($deadlineOverflow instanceof ClockRefused, 'an overflowing context deadline is refused');

$shieldOverflow = Runtime::deterministic()->run(static function (Context $context): ?\Throwable {
    Time::sleepNanoseconds(PHP_INT_MAX - 1);
    try {
        $context->shielded(static fn (): null => null, 0.000_000_002);
    } catch (\Throwable $error) {
        return $error;
    }

    return null;
});
$assert($shieldOverflow instanceof ClockRefused, 'an overflowing shield deadline is refused');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
