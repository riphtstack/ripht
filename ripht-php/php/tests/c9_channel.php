<?php

declare(strict_types=1);

/**
 * C9 — Channel / select: the streaming primitive. Bounded buffer + backpressure,
 * capacity-0 rendezvous, fan-out, select fan-in, close/drain, send-on-closed,
 * deadline-cancels-a-parked-receive, and deadlock → HostFault. Same-scheduler,
 * no native. Straight-line, no async/await.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c9_channel -- --test-threads=1
 *   ./target/debug/run_php php/tests/c9_channel.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Cancelled;
use Ripht\Contract\CancelCause;
use Ripht\Contract\ChannelClosed;
use Ripht\Contract\Context;
use Ripht\Contract\HostFault;
use Ripht\Contract\SendOnClosed;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * 1) Bounded buffer + backpressure + FIFO: a capacity-1 channel forces the producer
 *    to park between sends until the consumer drains; order is preserved.
 */
$order = new Runtime()->run(static function (Context $c): array {
    $channel = $c->channel(1);
    $received = [];
    $c->parallel([
        static function (Context $x) use ($channel): void {
            foreach (['A', 'B', 'C'] as $item) {
                $channel->send($item);
            }
            $channel->close();
        },
        static function (Context $x) use ($channel, &$received): void {
            try {
                while (true) {
                    $received[] = $channel->receive();
                }
            } catch (ChannelClosed) {
                /** Drained. */
            }
        },
    ]);

    return $received;
});
$assert($order === ['A', 'B', 'C'], 'a bounded channel preserves FIFO under backpressure (got: ' . implode(',', $order) . ')');

/** 2) capacity-0 rendezvous: send and receive hand off directly, no buffer. */
$rendezvous = new Runtime()->run(static function (Context $c): mixed {
    $channel = $c->channel(0);
    $result = null;
    $c->parallel([
        static fn (Context $x): mixed => $channel->send('rendezvous'),
        static function (Context $x) use ($channel, &$result): void {
            $result = $channel->receive();
        },
    ]);

    return $result;
});
$assert($rendezvous === 'rendezvous', 'a capacity-0 channel rendezvouses a sender and receiver');

/** 3) Fan-out: one producer, three consumers; every value is consumed exactly once. */
$sum = new Runtime()->run(static function (Context $c): int {
    $channel = $c->channel(4);
    $total = 0;
    $works = [
        static function (Context $x) use ($channel): void {
            for ($i = 1; $i <= 6; $i++) {
                $channel->send($i);
            }
            $channel->close();
        },
    ];
    for ($k = 0; $k < 3; $k++) {
        $works[] = static function (Context $x) use ($channel, &$total): void {
            try {
                while (true) {
                    $total += $channel->receive();
                }
            } catch (ChannelClosed) {
                /** Drained. */
            }
        };
    }
    $c->parallel($works);

    return $total;
});
$assert($sum === 21, 'fan-out to three consumers drains every value once (1..6 = 21, got ' . $sum . ')');

/** 4) select fan-in: pull from whichever of two channels is ready, dropping each as it closes. */
$fan = new Runtime()->run(static function (Context $c): array {
    $a = $c->channel(2);
    $b = $c->channel(2);
    $out = [];
    $c->parallel([
        static function (Context $x) use ($a): void {
            $a->send('a1');
            $a->send('a2');
            $a->close();
        },
        static function (Context $x) use ($b): void {
            $b->send('b1');
            $b->close();
        },
        static function (Context $x) use ($c, $a, $b, &$out): void {
            $openA = true;
            $openB = true;
            while ($openA || $openB) {
                $channels = [];
                if ($openA) {
                    $channels[] = $a;
                }
                if ($openB) {
                    $channels[] = $b;
                }
                $ready = $c->select(...$channels);
                if ($ready->closed) {
                    if ($ready->channel === $a) {
                        $openA = false;
                    } else {
                        $openB = false;
                    }

                    continue;
                }
                $out[] = $ready->value;
            }
        },
    ]);
    sort($out);

    return $out;
});
$assert($fan === ['a1', 'a2', 'b1'], 'select fans in across channels until each closes (got: ' . implode(',', $fan) . ')');

/** 5) close drains the buffer, THEN receive throws ChannelClosed. */
$drain = new Runtime()->run(static function (Context $c): array {
    $channel = $c->channel(3);
    $channel->send('x');
    $channel->send('y');
    $channel->close();
    $out = [];
    $closedSeen = false;
    try {
        while (true) {
            $out[] = $channel->receive();
        }
    } catch (ChannelClosed) {
        $closedSeen = true;
    }

    return ['out' => $out, 'closedSeen' => $closedSeen];
});
$assert($drain['out'] === ['x', 'y'] && $drain['closedSeen'] === true, 'close drains the buffer then receive throws ChannelClosed');

/** 6) send on a closed channel throws SendOnClosed. */
$sendClosed = new Runtime()->run(static function (Context $c): bool {
    $channel = $c->channel(1);
    $channel->close();
    try {
        $channel->send('nope');

        return false;
    } catch (SendOnClosed) {
        return true;
    }
});
$assert($sendClosed === true, 'send on a closed channel throws SendOnClosed');

/** 7) A deadline releases a fiber parked in receive() → Cancelled(Deadline), no hang. */
$t0 = hrtime(true);
$deadlined = new Runtime()->run(static fn (Context $c): array => $c->withDeadline(0.02)->parallel([
    static fn (Context $x): mixed => $x->channel(1)->receive(),
]));
$elapsedMs = (hrtime(true) - $t0) / 1_000_000;
$assert(
    $deadlined[0] instanceof Cancelled && $deadlined[0]->cause === CancelCause::Deadline,
    'a deadline releases a parked receive as Cancelled(Deadline)',
);
$assert($elapsedMs < 500.0, "the parked receive released at the deadline, not hung (elapsed {$elapsedMs}ms)");

/** 8) An all-blocked cycle nothing can wake settles as HostFault('deadlock'), not a hang. */
$deadlock = new Runtime()->run(static fn (Context $c): array => $c->parallel([
    /** No producer, no deadline. */
    static fn (Context $x): mixed => $x->channel(1)->receive(),
]));
$assert(
    $deadlock[0] instanceof HostFault && $deadlock[0]->reason === 'deadlock',
    'an unwakeable blocked cycle settles as HostFault(deadlock)',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
