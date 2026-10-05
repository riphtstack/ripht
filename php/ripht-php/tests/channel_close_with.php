<?php

declare(strict_types=1);

/**
 * `Channel::closeWith($last)` closes a channel and leaves one final value:
 *
 *   1) buffer_then_last — receivers drain the buffer, then get `$last` once, then `ChannelClosed`
 *   2) full_buffer_keeps_last — on a full buffer, where `offer` drops, `$last` is still delivered
 *   3) parked_receiver_takes_last — a receiver parked on a capacity-0 channel takes `$last` at once
 *   4) two_parked_receivers — one takes `$last`, the other gets `ChannelClosed`
 *   5) first_close_wins — a second `closeWith`, and one after `close()`, returns false and changes nothing
 *   6) select_order — `select` yields `$last` as a ready value, then the closed state
 *   7) parked_sender_refused — a parked sender gets `SendOnClosed`, and `offer` returns false after
 *   8) capacity_zero_no_receiver — with nobody parked, a later `receive` gets `$last`, then `ChannelClosed`
 *   9) reap_hook_beats_ownership_close — `closeWith` in an `onReap` hook of the channel's maker wins
 *      over the close that ends the maker's channels, so the reader sees `$last`
 *   10) parked_select_takes_last — a `select` parked across two channels takes `$last` from the one
 *      closed with it, and the other channel stays open
 *   11) cancelled_receiver_leaves_last — when the only parked receiver is cancelled, `$last` waits for
 *      the next reader instead of being lost
 *   12) null_last — `null` is a final value like any other
 *   Every case runs under the deterministic and the real runtime, and the two result sets must be
 *   identical.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/channel_close_with.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Channel\ChannelClosed;
use Ripht\Contract\Channel;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** What `$call` returns, or the short class name of what it throws. */
$outcome = static function (\Closure $call): mixed {
    try {
        return $call();
    } catch (\Throwable $error) {
        return new \ReflectionClass($error)->getShortName();
    }
};

/**
 * Every value `$channel` yields until it is closed, then the closing marker.
 *
 * @param Channel<mixed> $channel
 * @return list<mixed>
 */
$drain = static function (Channel $channel): array {
    $seen = [];
    for ($i = 0; $i < 10; $i++) {
        try {
            $seen[] = $channel->receive();
        } catch (ChannelClosed) {
            $seen[] = 'CLOSED';

            return $seen;
        }
    }

    return $seen;
};

$settled = static fn (Completion $c): mixed => $c->ok ? $c->value() : 'failed:' . $c->err();

/** @return array<string, mixed> */
$scenario = static function (Runtime $runtime) use ($outcome, $drain, $settled): array {
    $r = [];
    $runtime->run(static function (Context $c) use (&$r, $outcome, $drain, $settled): void {
        $buffered = $c->channel(2);
        $buffered->send('a');
        $buffered->send('b');
        $r['buffer_then_last'] = [$buffered->closeWith('end'), ...$drain($buffered)];

        $full = $c->channel(1);
        $full->send('kept');
        $r['full_buffer_keeps_last'] = [$full->offer('dropped'), $full->closeWith('cut'), ...$drain($full)];

        $rendezvous = $c->channel(0);
        $parked = $c->parallel([
            static fn (): mixed => $outcome(static fn (): mixed => $rendezvous->receive()),
            static function () use ($rendezvous): bool {
                Time::sleep(0.01);

                return $rendezvous->closeWith('cut');
            },
        ]);
        $r['parked_receiver_takes_last'] = array_map($settled, $parked);

        $pair = $c->channel(0);
        $two = $c->parallel([
            static fn (): mixed => $outcome(static fn (): mixed => $pair->receive()),
            static fn (): mixed => $outcome(static fn (): mixed => $pair->receive()),
            static function () use ($pair): bool {
                Time::sleep(0.01);

                return $pair->closeWith('cut');
            },
        ]);
        $received = array_map($settled, $two);
        sort($received);
        $r['two_parked_receivers'] = $received;

        $twice = $c->channel(1);
        $first = $twice->closeWith('first');
        $second = $twice->closeWith('second');
        $twice->close();
        $closedFirst = $c->channel(1);
        $closedFirst->close();
        $r['first_close_wins'] = [$first, $second, $closedFirst->closeWith('late'), ...$drain($twice), ...$drain($closedFirst)];

        $selectable = $c->channel(1);
        $selectable->closeWith('last');
        $one = $c->select($selectable);
        $two = $c->select($selectable);
        $r['select_order'] = [[$one->value, $one->closed], [$two->value, $two->closed]];

        $backpressured = $c->channel(1);
        $backpressured->send('held');
        $sent = $c->parallel([
            static fn (): mixed => $outcome(static function () use ($backpressured): string {
                $backpressured->send('blocked');

                return 'sent';
            }),
            static function () use ($backpressured): bool {
                Time::sleep(0.01);

                return $backpressured->closeWith('cut');
            },
        ]);
        $r['parked_sender_refused'] = [...array_map($settled, $sent), $backpressured->offer('after'), ...$drain($backpressured)];

        $zero = $c->channel(0);
        $r['capacity_zero_no_receiver'] = [$zero->closeWith('cut'), ...$drain($zero)];

        /** @var Channel<mixed>|null $owned */
        $owned = null;
        $c->parallel([
            static function (Context $maker) use (&$owned): void {
                $channel = $maker->channel(0);
                $owned = $channel;
                $maker->onReap(static function () use ($channel): void {
                    $channel->closeWith('cut');
                });
            },
        ]);
        $r['reap_hook_beats_ownership_close'] = $owned === null ? ['no channel'] : $drain($owned);

        $left = $c->channel(0);
        $right = $c->channel(0);
        $selected = $c->parallel([
            static function () use ($c, $left, $right): array {
                $ready = $c->select($left, $right);

                return [$ready->channel === $left, $ready->value, $ready->closed];
            },
            static function () use ($left): bool {
                Time::sleep(0.01);

                return $left->closeWith('cut');
            },
        ]);
        $r['parked_select_takes_last'] = [...array_map($settled, $selected), $outcome(static fn (): mixed => $left->receive()), $right->isClosed()];

        $abandoned = $c->channel(0);
        /** @var Context|null $leaving */
        $leaving = null;
        $cancelled = $c->parallel([
            static function (Context $x) use (&$leaving, $abandoned, $outcome): mixed {
                $leaving = $x;

                return $outcome(static fn (): mixed => $abandoned->receive());
            },
            static function () use (&$leaving, $abandoned): bool {
                Time::sleep(0.01);
                $leaving?->cancel();

                return $abandoned->closeWith('cut');
            },
        ]);
        $r['cancelled_receiver_leaves_last'] = [...array_map($settled, $cancelled), ...$drain($abandoned)];

        $nullable = $c->channel(1);
        $nullable->closeWith(null);
        $r['null_last'] = $drain($nullable);
    });

    return $r;
};

$expected = [
    'buffer_then_last' => [true, 'a', 'b', 'end', 'CLOSED'],
    'full_buffer_keeps_last' => [false, true, 'kept', 'cut', 'CLOSED'],
    'parked_receiver_takes_last' => ['cut', true],
    'two_parked_receivers' => ['ChannelClosed', 'cut', true],
    'first_close_wins' => [true, false, false, 'first', 'CLOSED', 'CLOSED'],
    'select_order' => [['last', false], [null, true]],
    'parked_sender_refused' => ['SendOnClosed', true, false, 'held', 'cut', 'CLOSED'],
    'capacity_zero_no_receiver' => [true, 'cut', 'CLOSED'],
    'reap_hook_beats_ownership_close' => ['cut', 'CLOSED'],
    'parked_select_takes_last' => [[true, 'cut', false], true, 'ChannelClosed', false],
    'cancelled_receiver_leaves_last' => ['CancelSignal', true, 'cut', 'CLOSED'],
    'null_last' => [null, 'CLOSED'],
];

$modes = [
    'deterministic' => $scenario(Runtime::deterministic()),
    'real' => $scenario(new Runtime()),
];
foreach ($modes as $mode => $results) {
    foreach ($expected as $label => $want) {
        $got = $results[$label] ?? 'missing';
        $assert($got === $want, "{$mode}: {$label}: " . json_encode($got));
    }
}
$assert($modes['deterministic'] === $modes['real'], 'deterministic and real runtimes give identical results');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
