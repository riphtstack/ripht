<?php

declare(strict_types=1);

/**
 * A channel belongs to the context that made it and is closed when that context ends.
 *
 *   1) receiver_released_by_the_makers_reap — a receiver in another scope parked on the channel
 *      gets `ChannelClosed` when the maker's frame is reaped, never `HostFault('deadlock')`
 *   2) sender_released_by_the_makers_reap — a parked sender gets `SendOnClosed`
 *   3) after_the_reap — `offer` returns false, `send` throws `SendOnClosed`, a buffered value still
 *      drains before `ChannelClosed`
 *   4) bare_scope_closes_with_its_creator — a `child()` scope's channel closes when the scope that
 *      derived it is reaped
 *   5) root_closes_after_the_loop — a channel the root made is closed by `reapAsRoot`, outside every fiber
 *   6) dropped_channels_leave_nothing — 10k channels made and dropped on the root leave no
 *      registration behind and do not grow memory
 *   Every case runs under the deterministic and the real runtime, and the two result sets must be
 *   identical.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/channel_reap.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Channel\ChannelClosed;
use Ripht\Channel\SendOnClosed;
use Ripht\Contract\Channel;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Outcome\HostFault;
use Ripht\Runtime\Context as RuntimeContext;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$settled = static fn (Completion $c): mixed => match (true) {
    $c->ok => $c->value(),
    $c instanceof HostFault => 'host-fault:' . $c->reason,
    default => 'failed:' . $c->err(),
};

/** What `$call` returns, or the short class name of what it throws. */
$outcome = static function (\Closure $call): mixed {
    try {
        return $call();
    } catch (\Throwable $error) {
        return new \ReflectionClass($error)->getShortName();
    }
};

/** @return array<string, mixed> */
$scenario = static function (Runtime $runtime) use ($settled, $outcome): array {
    $r = [];
    $kept = null;

    $runtime->run(static function (Context $c) use ($settled, $outcome, &$r, &$kept): void {
        /** @var ?Channel<mixed> $channel */
        $channel = null;
        $r['receiver_released_by_the_makers_reap'] = array_map($settled, $c->parallel([
            static function (Context $maker) use (&$channel): string {
                $channel = $maker->channel(0);
                Time::sleep(0.02);

                return 'maker-done';
            },
            static function (Context $other) use (&$channel, $outcome): mixed {
                Time::sleep(0.01);

                return $outcome(static fn (): mixed => $channel?->receive());
            },
        ]));

        $channel = null;
        $r['sender_released_by_the_makers_reap'] = array_map($settled, $c->parallel([
            static function (Context $maker) use (&$channel): string {
                $channel = $maker->channel(0);
                Time::sleep(0.02);

                return 'maker-done';
            },
            static function (Context $other) use (&$channel, $outcome): mixed {
                Time::sleep(0.01);

                return $outcome(static function () use ($channel): string {
                    $channel?->send('value');

                    return 'sent';
                });
            },
        ]));

        $buffered = null;
        $c->parallel([static function (Context $maker) use (&$buffered): void {
            $buffered = $maker->channel(2);
            $buffered->send('kept');
        }]);
        $r['after_the_reap'] = $buffered === null ? null : [
            $buffered->isClosed(),
            $buffered->offer('late'),
            $outcome(static function () use ($buffered): string {
                $buffered->send('late');

                return 'sent';
            }),
            $buffered->receive(),
            $outcome(static fn (): mixed => $buffered->receive()),
        ];

        $bare = null;
        $c->parallel([static function (Context $owner) use (&$bare): void {
            $bare = $owner->child()->channel(1);
        }]);
        $r['bare_scope_closes_with_its_creator'] = $bare?->isClosed();

        $kept = $c->channel(1);
        $r['root_open_during_the_run'] = $kept->isClosed();

        if ($c instanceof RuntimeContext) {
            for ($i = 0; $i < 100; $i++) {
                $c->channel(1);
            }
            gc_collect_cycles();
            $before = memory_get_usage();
            for ($i = 0; $i < 10_000; $i++) {
                $c->channel(1);
            }
            gc_collect_cycles();
            $grew = memory_get_usage() - $before;
            $info = $c->__debugInfo();
            $r['dropped_channels_leave_nothing'] = [$info['channels'] ?? null, $grew < 64 * 1024];
        }
    });
    $r['root_closes_after_the_loop'] = $kept?->isClosed();

    return $r;
};

$expected = [
    'receiver_released_by_the_makers_reap' => ['maker-done', 'ChannelClosed'],
    'sender_released_by_the_makers_reap' => ['maker-done', 'SendOnClosed'],
    'after_the_reap' => [true, false, 'SendOnClosed', 'kept', 'ChannelClosed'],
    'bare_scope_closes_with_its_creator' => true,
    'root_open_during_the_run' => false,
    'dropped_channels_leave_nothing' => [1, true],
    'root_closes_after_the_loop' => true,
];

$modes = [];
foreach (['deterministic' => Runtime::deterministic(...), 'real' => static fn (): Runtime => new Runtime()] as $mode => $make) {
    try {
        $modes[$mode] = $scenario($make());
    } catch (\Throwable $error) {
        $modes[$mode] = [];
        $failures[] = "{$mode}: threw " . $error::class . ": {$error->getMessage()}";
    }
}
foreach ($modes as $mode => $results) {
    foreach ($expected as $label => $want) {
        $got = $results[$label] ?? null;
        $assert(
            array_key_exists($label, $results) && $got === $want,
            "{$mode}: {$label} (got " . json_encode($got) . ')',
        );
    }
}
$assert($modes['deterministic'] === $modes['real'], 'deterministic and real runtimes give identical results');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
